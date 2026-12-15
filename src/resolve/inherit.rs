//! Single class inheritance: `class Dog: Animal, Pet { ... }`.
//!
//! [`expand`] runs on the merged program before derives. It copies the base
//! class's fields (first, in order) and methods into the subclass, so a `Dog`
//! is laid out as an `Animal` followed by its own fields and can be used
//! where an `Animal` is expected. An overridden base method is kept under a
//! `__super<depth>_<name>` name for `super().name(...)`.
//!
//! [`dispatch`] runs after derives and trait defaults. A method of a class
//! that a subclass overrides becomes a dispatcher that tests the object's
//! class and calls the override; every other method stays a static call.

use std::collections::{HashMap, HashSet};

use crate::ast::respan::Respan;
use crate::ast::{
    Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, Function, FunctionBody, Impl, Stmt,
    StmtKind, StructField, Type, TypeKind, TypePath, TypePathSegment,
};
use crate::error::{RavenError, ResolveError};
use crate::span::Span;

type FileKey = std::sync::Arc<std::path::PathBuf>;

/// What [`expand`] learned, for [`dispatch`].
#[derive(Default)]
pub struct Hierarchy {
    /// Class to its base class.
    base: HashMap<String, String>,
    /// Per class in a hierarchy, the methods it declares itself.
    declared: HashMap<String, HashSet<String>>,
}

fn err(msg: String, span: &Span) -> RavenError {
    RavenError::resolve(ResolveError::Other(msg), span.clone())
}

fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn is_derived(d: &Decl) -> bool {
    let f = d.span.file.to_string_lossy();
    f.starts_with("<derive") || f.starts_with(crate::resolve::derive::IMPLICIT_LABEL)
}

fn has_self(f: &Function) -> bool {
    f.params.first().is_some_and(|p| p.name == "self")
}

fn super_name(depth: usize, method: &str) -> String {
    format!("__super{depth}_{method}")
}

fn own_name(method: &str) -> String {
    format!("__own_{method}")
}

/// Whether `name` is spelled like a helper this pass generates.
fn reserved(name: &str) -> bool {
    if name.starts_with("__own_") || name.starts_with("__super_trait_") {
        return true;
    }
    name.strip_prefix("__super").is_some_and(|rest| {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with('_')
    })
}

fn check_reserved(items: &[Decl], ix: &ImplIndex, class: &str) -> Result<(), RavenError> {
    for i in ix.all(class) {
        if let Some(f) = impl_of(&items[i]).items.iter().find(|f| reserved(&f.name)) {
            return Err(err(
                format!(
                    "`{}` is reserved for inheritance helpers; rename this method",
                    f.name
                ),
                &f.span,
            ));
        }
    }
    Ok(())
}

/// Struct and trait names, and each file's selector imports, to tell a
/// class after `:` from a trait.
pub(crate) struct Names {
    pub(crate) structs: HashMap<String, usize>,
    traits: HashSet<String>,
    trait_decls: HashMap<String, usize>,
    imports: HashMap<FileKey, HashMap<String, String>>,
    /// Per file, names imported from a local module, by their namespaced
    /// name, and whole-module aliases by module key.
    local_names: HashMap<FileKey, HashMap<String, String>>,
    local_modules: HashMap<FileKey, HashMap<String, String>>,
}

/// The namespace key of the local module `path` imported from `file`.
fn local_key(file: &std::path::Path, path: &str) -> Option<String> {
    if !path.starts_with('.') {
        return None;
    }
    let mut p = file.parent()?.join(path);
    if p.extension().is_none() {
        p.set_extension("rv");
    }
    let canonical = p.canonicalize().unwrap_or(p);
    Some(crate::resolve::stdlib::local_module_key(&canonical))
}

impl Names {
    pub(crate) fn build(items: &[Decl]) -> Names {
        let mut n = Names {
            structs: HashMap::new(),
            traits: HashSet::new(),
            trait_decls: HashMap::new(),
            imports: HashMap::new(),
            local_names: HashMap::new(),
            local_modules: HashMap::new(),
        };
        for (i, d) in items.iter().enumerate() {
            match &d.kind {
                DeclKind::Struct(s) => {
                    n.structs.insert(s.name.clone(), i);
                }
                DeclKind::Trait(t) => {
                    n.traits.insert(t.name.clone());
                    n.trait_decls.insert(t.name.clone(), i);
                }
                DeclKind::Import(im) => {
                    let m = n.imports.entry(d.span.file.clone()).or_default();
                    for sel in &im.selectors {
                        m.insert(sel.local().to_string(), sel.name.clone());
                    }
                    if let crate::ast::ImportSource::Quoted(path) = &im.source {
                        if let Some(key) = local_key(&d.span.file, path) {
                            let file = d.span.file.clone();
                            if im.selectors.is_empty() {
                                let alias = im.alias.clone().or_else(|| {
                                    path.trim_end_matches(".rv")
                                        .rsplit(['/', '\\'])
                                        .next()
                                        .map(str::to_string)
                                });
                                if let Some(a) = alias {
                                    n.local_modules.entry(file).or_default().insert(a, key);
                                }
                            } else {
                                let names = n.local_names.entry(file).or_default();
                                for sel in &im.selectors {
                                    names.insert(
                                        sel.local().to_string(),
                                        crate::resolve::stdlib::mangle_local_fn(&key, &sel.name),
                                    );
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        n
    }

    /// The class `path` names from `file`, or `None` for a trait or an
    /// unknown name.
    /// Names imported into `file` from local modules, with their merged names.
    pub(crate) fn local_imports(&self, file: &FileKey) -> Vec<(String, String)> {
        self.local_names
            .get(file)
            .into_iter()
            .flatten()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect()
    }

    /// Whole-module aliases in `file`, each with the namespace its names
    /// are merged under.
    pub(crate) fn module_namespaces(&self, file: &FileKey) -> Vec<(String, String)> {
        let sep = crate::resolve::stdlib::NAMESPACE_SEP;
        self.local_modules
            .get(file)
            .into_iter()
            .flatten()
            .map(|(alias, key)| {
                let ns = crate::resolve::stdlib::mangle_local_fn(key, "");
                (alias.clone(), ns.trim_end_matches(sep).to_string())
            })
            .collect()
    }

    pub(crate) fn class(&self, path: &TypePath, file: &FileKey) -> Option<String> {
        let full = path
            .segments
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        // An import binding comes first: `from "./a" import Base as ToString`
        // names the class even though a trait is called `ToString`.
        let exact = match path.segments.as_slice() {
            [one] => self
                .local_names
                .get(file)
                .and_then(|m| m.get(&one.name))
                .cloned(),
            [module, name] => self
                .local_modules
                .get(file)
                .and_then(|m| m.get(&module.name))
                .map(|key| crate::resolve::stdlib::mangle_local_fn(key, &name.name)),
            _ => None,
        };
        if let Some(e) = exact {
            if self.traits.contains(&e) {
                return None;
            }
            if self.structs.contains_key(&e) {
                return Some(e);
            }
        }
        if self.traits.contains(&full) {
            return None;
        }
        if self.structs.contains_key(&full) {
            return Some(full);
        }
        let last = &path.segments.last()?.name;
        let want = if path.segments.len() == 1 {
            self.imports
                .get(file)
                .and_then(|m| m.get(last))
                .unwrap_or(last)
        } else {
            last
        };
        let suffix = |k: &&String| k.as_str() == want || short(k) == want;
        if self.traits.iter().any(|k| suffix(&k)) {
            return None;
        }
        let mut found = self.structs.keys().filter(suffix);
        match (found.next(), found.next()) {
            (Some(k), None) => Some(k.clone()),
            _ => None,
        }
    }
}

/// Every impl of each class: inherent impls and trait impls, by item index.
#[derive(Default)]
struct ImplIndex {
    inherent: HashMap<String, Vec<usize>>,
    traits: HashMap<String, Vec<usize>>,
}

impl ImplIndex {
    fn build(items: &[Decl], names: &Names) -> ImplIndex {
        let mut ix = ImplIndex::default();
        for (i, d) in items.iter().enumerate() {
            ix.add(i, d, names);
        }
        ix
    }

    fn add(&mut self, i: usize, d: &Decl, names: &Names) {
        let DeclKind::Impl(imp) = &d.kind else {
            return;
        };
        match &imp.for_type {
            None => {
                if let Some(c) = names.class(&imp.trait_or_type, &d.span.file) {
                    self.inherent.entry(c).or_default().push(i);
                }
            }
            Some(t) => {
                if let Some(c) = names.class(t, &d.span.file) {
                    self.traits.entry(c).or_default().push(i);
                }
            }
        }
    }

    fn all(&self, class: &str) -> Vec<usize> {
        let mut v: Vec<usize> = self.inherent.get(class).cloned().unwrap_or_default();
        v.extend(self.traits.get(class).cloned().unwrap_or_default());
        v
    }
}

fn impl_of(d: &Decl) -> &Impl {
    match &d.kind {
        DeclKind::Impl(i) => i,
        _ => unreachable!("impl index points at an impl"),
    }
}

fn impl_of_mut(d: &mut Decl) -> &mut Impl {
    match &mut d.kind {
        DeclKind::Impl(i) => i,
        _ => unreachable!("impl index points at an impl"),
    }
}

fn class_path(name: &str, span: &Span) -> TypePath {
    TypePath {
        segments: vec![TypePathSegment {
            name: name.to_string(),
            generics: Vec::new(),
            span: span.clone(),
        }],
        span: span.clone(),
    }
}

fn render_path(p: &TypePath) -> String {
    p.segments
        .iter()
        .map(|s| {
            if s.generics.is_empty() {
                s.name.clone()
            } else {
                let gs: Vec<String> = s.generics.iter().map(|g| render(g, "")).collect();
                format!("{}[{}]", s.name, gs.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// A type as text, with `Self` spelled as `self_name`.
fn render(t: &Type, self_name: &str) -> String {
    match &t.kind {
        TypeKind::Path(p) if p.segments.len() == 1 && p.segments[0].name == "Self" => {
            self_name.to_string()
        }
        TypeKind::Path(p) => render_path(p),
        TypeKind::Optional(inner) => format!("{}?", render(inner, self_name)),
        TypeKind::Dyn(p) => format!("dyn {}", render_path(p)),
        TypeKind::Unit => "()".into(),
        TypeKind::Function { params, ret } => {
            let ps: Vec<String> = params.iter().map(|p| render(p, self_name)).collect();
            format!("fun({}) -> {}", ps.join(", "), render(ret, self_name))
        }
    }
}

/// A copy of the base class method `f` for a subclass's inherent impl.
/// `Self` in its types still means the base class, as where it was written;
/// the receiver is the subclass.
fn copy_from(base: &str, f: &Function) -> Function {
    let sp = f.span.clone();
    let subst = HashMap::from([(
        "Self".to_string(),
        Type {
            kind: TypeKind::Path(class_path(base, &sp)),
            span: sp,
        },
    )]);
    let mut g = f.clone();
    Respan::new(crate::span::next_copy_id(), &subst).function(&mut g);
    if let Some(p) = g.params.first_mut().filter(|p| p.name == "self") {
        if let Some(orig) = f.params.first() {
            p.ty = orig.ty.clone();
            Respan::new(crate::span::next_copy_id(), &HashMap::new()).ty(&mut p.ty);
        }
    }
    g
}

fn copy_fn(f: &Function) -> Function {
    let mut g = f.clone();
    Respan::new(crate::span::next_copy_id(), &HashMap::new()).function(&mut g);
    g
}

/// Copy the base class's fields and methods into each subclass, and
/// rewrite `super().m(...)`.
pub fn expand(items: &mut Vec<Decl>, split: &mut usize) -> Result<Hierarchy, RavenError> {
    let mut h = Hierarchy::default();
    let names = Names::build(items);
    let mut remove: HashSet<usize> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, d) in items.iter().enumerate() {
        let DeclKind::Impl(imp) = &d.kind else {
            continue;
        };
        if !imp.from_class {
            continue;
        }
        let Some(for_ty) = &imp.for_type else {
            continue;
        };
        let Some(sub) = names.class(for_ty, &d.span.file) else {
            continue;
        };
        let first = seen.insert(sub.clone());
        let Some(base) = names.class(&imp.trait_or_type, &d.span.file) else {
            continue;
        };
        let at = &imp.trait_or_type.span;
        let (bname, sname) = (short(&base), short(&sub));
        if h.base.contains_key(&sub) {
            return Err(err(
                format!("`{sname}` already extends a class; a class can extend only one"),
                at,
            ));
        }
        if !first {
            return Err(err(
                format!("`{bname}` is a class, so it must come first after `:`, before the traits"),
                at,
            ));
        }
        let decl_of = |n: &str| match &items[names.structs[n]].kind {
            DeclKind::Struct(s) => s,
            _ => unreachable!(),
        };
        if !decl_of(&base).generics.is_empty() || !decl_of(&sub).generics.is_empty() {
            return Err(err(
                "a class with type parameters cannot extend or be extended yet".into(),
                at,
            ));
        }
        if decl_of(&base).repr_c || decl_of(&sub).repr_c {
            return Err(err("a `@repr(C)` class cannot use inheritance".into(), at));
        }
        if !imp
            .trait_or_type
            .segments
            .iter()
            .all(|s| s.generics.is_empty())
        {
            return Err(err(format!("`{bname}` takes no type arguments"), at));
        }
        h.base.insert(sub, base);
        remove.insert(i);
    }

    // `super()` in a class that extends nothing reaches its traits' defaults.
    let mut ix = ImplIndex::build(items, &names);
    // Before any helper is generated, so only user methods are checked.
    let mut members: Vec<&String> = h.base.keys().chain(h.base.values()).collect();
    members.sort();
    members.dedup();
    for class in members {
        check_reserved(items, &ix, class)?;
    }
    let mut plain: Vec<String> = ix
        .inherent
        .keys()
        .chain(ix.traits.keys())
        .filter(|c| !h.base.contains_key(*c))
        .cloned()
        .collect();
    plain.sort();
    plain.dedup();
    for class in plain {
        let uses = ix.all(&class).into_iter().any(|i| {
            impl_of(&items[i])
                .items
                .iter()
                .any(|f| find_super(f).is_some())
        });
        if uses {
            check_reserved(items, &ix, &class)?;
            let (extra, _) = rewrite_super(items, &names, &ix, &class, None)?;
            push_inherent(items, &names, &mut ix, &class, extra);
        }
    }

    if h.base.is_empty() {
        mark_abstract(items, &names, &ix);
        return Ok(h);
    }

    let mut depth: HashMap<String, usize> = HashMap::new();
    for sub in h.base.keys() {
        let mut d = 0;
        let mut cur = sub;
        while let Some(b) = h.base.get(cur) {
            d += 1;
            cur = b;
            if d > h.base.len() {
                let span = match &items[names.structs[sub]].kind {
                    DeclKind::Struct(s) => s.name_span.clone(),
                    _ => unreachable!(),
                };
                return Err(err(
                    format!("`{}` extends itself through its base classes", short(sub)),
                    &span,
                ));
            }
        }
        depth.insert(sub.clone(), d);
    }
    for b in h.base.values() {
        depth.entry(b.clone()).or_insert(0);
    }

    *split -= remove.iter().filter(|&&i| i < *split).count();
    let mut k = 0;
    items.retain(|_| {
        let keep = !remove.contains(&k);
        k += 1;
        keep
    });
    let names = Names::build(items);
    ix = ImplIndex::build(items, &names);

    for class in depth.keys() {
        let mut own = HashSet::new();
        for i in ix.all(class) {
            for f in &impl_of(&items[i]).items {
                own.insert(f.name.clone());
            }
        }
        h.declared.insert(class.clone(), own);
    }

    let mut order: Vec<String> = h.base.keys().cloned().collect();
    order.sort_by_key(|c| (depth[c], c.clone()));
    for class in &order {
        let base = h.base[class].clone();
        inherit_one(items, &names, &mut ix, &h, class, &base, depth[&base])?;
    }
    mark_abstract(items, &names, &ix);
    Ok(h)
}

/// The span of a `super()` call in `f`, if any.
/// The span of a `super().m(...)` call in `f`, if any.
fn find_super(f: &Function) -> Option<Span> {
    let mut f = f.clone();
    let mut found = None;
    crate::ast::visit::exprs_in_fn(&mut f, &mut |e: &mut Expr| {
        if let ExprKind::MethodCall { receiver, .. } = &e.kind {
            if found.is_none() && is_super(receiver) {
                found = Some(receiver.span.clone());
            }
        }
    });
    found
}

fn is_super(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Call { callee, args } => {
            args.is_empty()
                && matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "super")
        }
        _ => false,
    }
}

fn inherit_one(
    items: &mut Vec<Decl>,
    names: &Names,
    ix: &mut ImplIndex,
    h: &Hierarchy,
    class: &str,
    base: &str,
    base_depth: usize,
) -> Result<(), RavenError> {
    let ci = names.structs[class];
    let bi = names.structs[base];
    let (cname, bname) = (short(class).to_string(), short(base).to_string());

    // Fields: the base's first, so the layouts share a prefix.
    let base_fields: Vec<StructField> = match &items[bi].kind {
        DeclKind::Struct(s) => s.fields.clone(),
        _ => unreachable!(),
    };
    let class_span = items[ci].span.clone();
    if let DeclKind::Struct(s) = &mut items[ci].kind {
        let none = HashMap::new();
        let r = Respan::new(crate::span::next_copy_id(), &none);
        let mut fields = Vec::with_capacity(base_fields.len() + s.fields.len());
        for mut f in base_fields {
            if let Some(own) = s.fields.iter().find(|o| o.name == f.name) {
                return Err(err(
                    format!(
                        "`{cname}` declares field `{}`, which it already inherits from `{bname}`",
                        f.name
                    ),
                    &own.span,
                ));
            }
            r.ty(&mut f.ty);
            if let Some(d) = &mut f.default {
                r.expr(d);
            }
            f.span = f.span.in_copy(crate::span::next_copy_id());
            fields.push(f);
        }
        fields.append(&mut s.fields);
        s.fields = fields;
        s.base = Some(base.to_string());
    }

    let own = &h.declared[class];
    let mut add_inherent: Vec<Function> = Vec::new();
    let base_inherent = ix.inherent.get(base).cloned().unwrap_or_default();
    for i in base_inherent {
        for f in impl_of(&items[i]).items.clone() {
            if own.contains(&f.name) && has_self(&f) {
                if let Some((ci, cp, _)) = find_method(items, ix, class, &f.name) {
                    let g = &impl_of(&items[ci]).items[cp];
                    if !has_self(g) {
                        return Err(err(
                            format!(
                                "`{cname}.{}` takes no `self`, so it cannot override the method `{bname}.{}`",
                                f.name, f.name
                            ),
                            &g.span,
                        ));
                    }
                }
            }
            if own.contains(&f.name) {
                if has_self(&f)
                    && !f.name.starts_with("__")
                    && !matches!(f.body, FunctionBody::None)
                {
                    let mut g = copy_from(base, &f);
                    g.name = super_name(base_depth, &f.name);
                    add_inherent.push(g);
                }
            } else {
                add_inherent.push(copy_from(base, &f));
            }
        }
    }

    let base_traits = ix.traits.get(base).cloned().unwrap_or_default();
    for i in base_traits {
        if is_derived(&items[i]) {
            continue;
        }
        let bimpl = impl_of(&items[i]).clone();
        let key = render_path(&bimpl.trait_or_type);
        let last = bimpl.trait_or_type.segments.last().map(|s| s.name.clone());
        let mut target = ix.traits.get(class).and_then(|v| {
            v.iter().copied().find(|&j| {
                let t = &impl_of(&items[j]).trait_or_type;
                render_path(t) == key
            })
        });
        if target.is_none() {
            target = ix.traits.get(class).and_then(|v| {
                v.iter().copied().find(|&j| {
                    let t = &impl_of(&items[j]).trait_or_type;
                    t.segments.last().map(|s| s.name.clone()) == last
                        && t.segments.iter().all(|s| s.generics.is_empty())
                        && bimpl
                            .trait_or_type
                            .segments
                            .iter()
                            .all(|s| s.generics.is_empty())
                        && !is_derived(&items[j])
                })
            });
        }
        if target.is_none() {
            target = Some(new_trait_impl(items, ix, class, &class_span, &bimpl));
        }
        for f in &bimpl.items {
            let in_trait =
                target.is_some_and(|j| impl_of(&items[j]).items.iter().any(|g| g.name == f.name));
            let moved = if in_trait {
                None
            } else {
                take_inherent(items, ix, class, &f.name)
            };
            if (in_trait || moved.is_some()) && has_self(f) && !matches!(f.body, FunctionBody::None)
            {
                let mut g = copy_from(base, f);
                g.name = super_name(base_depth, &f.name);
                add_inherent.push(g);
            }
            if in_trait {
                continue;
            }
            let j = target.expect("created above");
            let g = moved.unwrap_or_else(|| copy_fn(f));
            impl_of_mut(&mut items[j]).items.push(g);
        }
    }

    push_inherent(items, names, ix, class, add_inherent);
    let (mut extra, used) = rewrite_super(items, names, ix, class, Some((base, base_depth)))?;
    for m in used {
        let sup = super_name(base_depth, &m);
        if find_method(items, ix, class, &sup).is_some() || extra.iter().any(|f| f.name == sup) {
            continue;
        }
        if let Some((i, p, _)) = find_method(items, ix, base, &m) {
            let mut g = copy_from(base, &impl_of(&items[i]).items[p]);
            g.name = sup;
            extra.push(g);
        }
    }
    push_inherent(items, names, ix, class, extra);
    Ok(())
}

fn new_trait_impl(
    items: &mut Vec<Decl>,
    ix: &mut ImplIndex,
    class: &str,
    class_span: &Span,
    bimpl: &Impl,
) -> usize {
    let sp = class_span.in_copy(crate::span::next_copy_id());
    let mut path = bimpl.trait_or_type.clone();
    Respan::new(crate::span::next_copy_id(), &HashMap::new()).path(&mut path);
    items.push(Decl {
        kind: DeclKind::Impl(Impl {
            generics: Vec::new(),
            trait_or_type: path,
            for_type: Some(class_path(class, &sp)),
            items: Vec::new(),
            from_class: true,
            span: sp.clone(),
        }),
        span: sp,
    });
    let j = items.len() - 1;
    ix.traits.entry(class.to_string()).or_default().push(j);
    j
}

/// Rewrite `super().m(args)` in `class`'s methods to call the base class's
/// `m`, or the default `m` of a trait the class implements. Returns the
/// trait default copies the class needs.
fn rewrite_super(
    items: &mut [Decl],
    names: &Names,
    ix: &ImplIndex,
    class: &str,
    base: Option<(&str, usize)>,
) -> Result<(Vec<Function>, Vec<String>), RavenError> {
    let mut used: Vec<String> = Vec::new();
    let mut base_methods: HashMap<String, bool> = HashMap::new();
    if let Some((b, _)) = base {
        for i in ix.all(b) {
            for f in &impl_of(&items[i]).items {
                base_methods.insert(f.name.clone(), matches!(f.body, FunctionBody::None));
            }
        }
    }
    let mut wanted: Vec<(String, Span)> = Vec::new();
    let mut error = None;
    for i in ix.all(class) {
        for f in &mut impl_of_mut(&mut items[i]).items {
            crate::ast::visit::exprs_in_fn(f, &mut |e: &mut Expr| {
                if error.is_some() {
                    return;
                }
                let span = e.span.clone();
                let ExprKind::MethodCall { receiver, name, .. } = &mut e.kind else {
                    return;
                };
                if !is_super(receiver) {
                    return;
                }
                match (base, base_methods.get(name.as_str())) {
                    (Some((b, _)), Some(true)) => {
                        error = Some(err(
                            format!(
                                "`{}.{name}` is abstract, so there is no base method to call",
                                short(b)
                            ),
                            &span,
                        ))
                    }
                    (Some((_, depth)), Some(false)) => {
                        receiver.kind = ExprKind::SelfLower;
                        used.push(name.clone());
                        *name = super_name(depth, name);
                    }
                    _ => {
                        receiver.kind = ExprKind::SelfLower;
                        wanted.push((name.clone(), span));
                        *name = format!("__super_trait_{name}");
                    }
                }
            });
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    let mut out: Vec<Function> = Vec::new();
    for (m, span) in wanted {
        if out.iter().any(|f| f.name == format!("__super_trait_{m}")) {
            continue;
        }
        match trait_default(items, names, ix, class, &m) {
            Some(mut f) => {
                f.name = format!("__super_trait_{m}");
                out.push(f);
            }
            None => {
                let msg = match base {
                    Some((b, _)) => format!(
                        "base class `{}` has no method `{m}`, and no trait of `{}` gives a default for it",
                        short(b),
                        short(class)
                    ),
                    None => format!(
                        "`super().{m}()` needs a base class or a trait default for `{m}`, and `{}` has neither",
                        short(class)
                    ),
                };
                return Err(err(msg, &span));
            }
        }
    }
    Ok((out, used))
}

/// A copy of the default body of `m` in a trait that `class` implements.
fn trait_default(
    items: &[Decl],
    names: &Names,
    ix: &ImplIndex,
    class: &str,
    m: &str,
) -> Option<Function> {
    // Each trait the class implements, then their supertraits, nearest first.
    let mut queue: std::collections::VecDeque<TypePath> = ix
        .traits
        .get(class)?
        .iter()
        .map(|&i| impl_of(&items[i]).trait_or_type.clone())
        .collect();
    let mut seen: HashSet<usize> = HashSet::new();
    while let Some(path) = queue.pop_front() {
        let Some(seg) = path.segments.last() else {
            continue;
        };
        let full = path
            .segments
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let ti = names.trait_decls.get(&full).copied().or_else(|| {
            let mut found = names
                .trait_decls
                .iter()
                .filter(|(k, _)| short(k) == seg.name);
            match (found.next(), found.next()) {
                (Some((_, &t)), None) => Some(t),
                _ => None,
            }
        });
        let Some(ti) = ti.filter(|&t| seen.insert(t)) else {
            continue;
        };
        let DeclKind::Trait(t) = &items[ti].kind else {
            continue;
        };
        let subst: HashMap<String, Type> = t
            .generics
            .iter()
            .map(|g| g.name.clone())
            .zip(seg.generics.iter().cloned())
            .collect();
        let member = t
            .members
            .iter()
            .find(|f| f.name == m && !matches!(f.body, FunctionBody::None));
        if let Some(member) = member {
            let mut f = member.clone();
            let mut subst = subst.clone();
            for g in &member.generics {
                subst.remove(&g.name);
            }
            Respan::new(crate::span::next_copy_id(), &subst).function(&mut f);
            return Some(f);
        }
        for sup in &t.supertraits {
            let mut sup = sup.clone();
            Respan::new(crate::span::next_copy_id(), &subst).path(&mut sup);
            queue.push_back(sup);
        }
    }
    None
}

/// Add `fns` to `class`'s inherent impl, creating one when it has none.
fn push_inherent(
    items: &mut Vec<Decl>,
    names: &Names,
    ix: &mut ImplIndex,
    class: &str,
    fns: Vec<Function>,
) {
    if fns.is_empty() {
        return;
    }
    let found = ix.inherent.get(class).and_then(|v| {
        v.iter()
            .copied()
            .find(|&i| impl_of(&items[i]).from_class)
            .or(v.first().copied())
    });
    let t = match found {
        Some(t) => t,
        None => {
            let sp = items[names.structs[class]]
                .span
                .in_copy(crate::span::next_copy_id());
            items.push(Decl {
                kind: DeclKind::Impl(Impl {
                    generics: Vec::new(),
                    trait_or_type: class_path(class, &sp),
                    for_type: None,
                    items: Vec::new(),
                    from_class: true,
                    span: sp.clone(),
                }),
                span: sp,
            });
            let t = items.len() - 1;
            ix.inherent.entry(class.to_string()).or_default().push(t);
            t
        }
    };
    impl_of_mut(&mut items[t]).items.extend(fns);
}

/// Remove and return the class's own inherent method `name`.
fn take_inherent(items: &mut [Decl], ix: &ImplIndex, class: &str, name: &str) -> Option<Function> {
    for &i in ix.inherent.get(class)? {
        let imp = impl_of_mut(&mut items[i]);
        if let Some(p) = imp.items.iter().position(|f| f.name == name) {
            return Some(imp.items.remove(p));
        }
    }
    None
}

/// Record each class's methods without a body and give them one that
/// panics, so the class cannot be built but its subclasses can call them.
fn mark_abstract(items: &mut [Decl], names: &Names, ix: &ImplIndex) {
    for (class, &si) in &names.structs {
        let mut abstract_methods = Vec::new();
        for i in ix.all(class) {
            for f in &mut impl_of_mut(&mut items[i]).items {
                if !matches!(f.body, FunctionBody::None) {
                    continue;
                }
                abstract_methods.push(f.name.clone());
                let sp = |_: ()| f.span.in_copy(crate::span::next_copy_id());
                let msg = format!("abstract method `{}.{}` called", short(class), f.name);
                f.body = FunctionBody::Expr(Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(Expr {
                            kind: ExprKind::Ident {
                                name: "panic".into(),
                                generics: Vec::new(),
                            },
                            span: sp(()),
                        }),
                        args: vec![Expr {
                            kind: ExprKind::Str(msg),
                            span: sp(()),
                        }],
                    },
                    span: sp(()),
                });
            }
        }
        if let DeclKind::Struct(s) = &mut items[si].kind {
            abstract_methods.sort();
            s.abstract_methods = abstract_methods;
        }
    }
}

/// Turn each method that a subclass overrides into a dispatcher on the
/// object's class.
pub fn dispatch(items: &mut Vec<Decl>, h: &Hierarchy) -> Result<(), RavenError> {
    if h.base.is_empty() {
        return Ok(());
    }
    let names = Names::build(items);
    let mut ix = ImplIndex::build(items, &names);
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (sub, base) in &h.base {
        children
            .entry(base.as_str())
            .or_default()
            .push(sub.as_str());
    }
    let depth = |c: &str| {
        let mut d = 0;
        let mut cur = c;
        while let Some(b) = h.base.get(cur) {
            d += 1;
            cur = b;
        }
        d
    };
    let descendants = |c: &str| {
        let mut out: Vec<String> = Vec::new();
        let mut stack = vec![c];
        while let Some(x) = stack.pop() {
            for &k in children.get(x).map(|v| v.as_slice()).unwrap_or(&[]) {
                out.push(k.to_string());
                stack.push(k);
            }
        }
        out.sort_by_key(|k| (std::cmp::Reverse(depth(k)), k.clone()));
        out
    };
    let is_sub = |d: &str, b: &str| {
        let mut cur = d;
        loop {
            if cur == b {
                return true;
            }
            match h.base.get(cur) {
                Some(x) => cur = x,
                None => return false,
            }
        }
    };

    // (class, method) -> the overriding classes, deepest first.
    let mut plans: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut parents: Vec<&str> = children.keys().copied().collect();
    parents.sort();
    for c in parents {
        // Dispatch goes by method name, so a subclassed class cannot keep an
        // inherent method and a trait method under one name.
        for k in std::iter::once(c.to_string()).chain(descendants(c)) {
            let own: HashSet<&str> = ix
                .inherent
                .get(&k)
                .into_iter()
                .flatten()
                .flat_map(|&i| impl_of(&items[i]).items.iter())
                .map(|f| f.name.as_str())
                .collect();
            for &i in ix.traits.get(&k).into_iter().flatten() {
                let imp = impl_of(&items[i]);
                if let Some(f) = imp.items.iter().find(|f| own.contains(f.name.as_str())) {
                    let t = imp.trait_or_type.segments.last().map_or("", |s| &s.name);
                    return Err(err(
                        format!(
                            "`{}` has its own `{}` and one from `{}`; a class in an inheritance chain cannot have both",
                            short(&k),
                            f.name,
                            short(t)
                        ),
                        &f.span,
                    )
                    .with_hint("rename one of them"));
                }
            }
        }
        let mut methods: Vec<(usize, usize)> = Vec::new();
        for i in ix.all(c) {
            for (p, f) in impl_of(&items[i]).items.iter().enumerate() {
                if has_self(f) && !f.name.starts_with("__") {
                    methods.push((i, p));
                }
            }
        }
        let below = descendants(c);
        for (i, p) in methods {
            let f = &impl_of(&items[i]).items[p];
            let m = f.name.clone();
            let mut over = Vec::new();
            for d in &below {
                let Some((di, dp, derived)) = find_method(items, &ix, d, &m) else {
                    continue;
                };
                let declared = derived || h.declared.get(d).is_some_and(|s| s.contains(&m));
                if !declared {
                    continue;
                }
                let g = &impl_of(&items[di]).items[dp];
                if !has_self(g) {
                    continue;
                }
                if !compatible(f, c, g, d, &is_sub) {
                    // `Self` names each class in its own method, so `Self`
                    // overrides cannot dispatch; anything else that differs
                    // is a mismatch.
                    let self_only = (mentions_self(f) || mentions_self(g))
                        && compatible(f, "Self", g, "Self", &is_sub);
                    if derived || self_only {
                        continue;
                    }
                    return Err(err(
                        format!(
                            "`{}.{m}` overrides `{}.{m}` with a different signature, so a call through `{}` could not reach it",
                            short(d),
                            short(c),
                            short(c)
                        ),
                        &g.span,
                    ));
                }
                over.push(d.clone());
            }
            // A method shared by a trait impl and its synthesized supertrait
            // impls is planned once.
            if !over.is_empty() && !plans.iter().any(|(pc, pm, _)| pc == c && *pm == m) {
                plans.push((c.to_string(), m, over));
            }
        }
    }
    if plans.is_empty() {
        return Ok(());
    }
    let dispatched: HashSet<(String, String)> = plans
        .iter()
        .map(|(c, m, _)| (c.clone(), m.clone()))
        .collect();

    for (c, m, over) in plans {
        let sites: Vec<(usize, usize)> = ix
            .all(&c)
            .into_iter()
            .flat_map(|i| {
                impl_of(&items[i])
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.name == m && has_self(f))
                    .map(move |(p, _)| (i, p))
                    .collect::<Vec<_>>()
            })
            .collect();
        let (i0, p0) = *sites.first().expect("planned method exists");
        let mut own = impl_of(&items[i0]).items[p0].clone();
        own.name = own_name(&m);
        let mut mk_base = None;
        for (i, p) in sites {
            let f = &mut impl_of_mut(&mut items[i]).items[p];
            let mut disp = Function {
                body: FunctionBody::None,
                ..f.clone()
            };
            Respan::new(crate::span::next_copy_id(), &HashMap::new()).function(&mut disp);
            let mk = Mk {
                base: disp.span.clone(),
            };
            let unit = disp
                .ret
                .as_ref()
                .is_none_or(|t| matches!(t.kind, TypeKind::Unit));
            let args = |mk: &Mk| -> Vec<Expr> {
                disp.params
                    .iter()
                    .skip(1)
                    .map(|p| mk.ident(&p.name))
                    .collect()
            };
            let mut stmts = Vec::new();
            for d in &over {
                let target = if dispatched.contains(&(d.clone(), m.clone())) {
                    own_name(&m)
                } else {
                    m.clone()
                };
                let cond = mk.e(ExprKind::Call {
                    callee: Box::new(mk.ident("isinstance")),
                    args: vec![mk.e(ExprKind::SelfLower), mk.ident(d)],
                });
                let recv = mk.e(ExprKind::Call {
                    callee: Box::new(mk.e(ExprKind::Ident {
                        name: "__downcast".into(),
                        generics: vec![mk.class_ty(d)],
                    })),
                    args: vec![mk.e(ExprKind::SelfLower)],
                });
                let call = mk.e(ExprKind::MethodCall {
                    receiver: Box::new(recv),
                    name: target,
                    generics: Vec::new(),
                    args: args(&mk),
                });
                let then = mk.block(mk.ret(call, unit));
                stmts.push(mk.stmt(StmtKind::Expr(mk.e(ExprKind::If {
                    cond: Box::new(cond),
                    then_branch: then,
                    else_branch: None::<Box<ElseBranch>>,
                }))));
            }
            let call = mk.e(ExprKind::MethodCall {
                receiver: Box::new(mk.e(ExprKind::SelfLower)),
                name: own_name(&m),
                generics: Vec::new(),
                args: args(&mk),
            });
            stmts.extend(mk.ret(call, unit));
            disp.body = FunctionBody::Block(Block {
                stmts,
                trailing: None,
                span: mk.sp(),
            });
            mk_base = Some(disp.span.clone());
            *f = disp;
        }
        let mk = Mk {
            base: mk_base.expect("one site at least"),
        };

        let target = match ix.inherent.get(&c).and_then(|v| v.first().copied()) {
            Some(t) => t,
            None => {
                let sp = mk.sp();
                items.push(Decl {
                    kind: DeclKind::Impl(Impl {
                        generics: Vec::new(),
                        trait_or_type: class_path(&c, &sp),
                        for_type: None,
                        items: Vec::new(),
                        from_class: true,
                        span: sp.clone(),
                    }),
                    span: sp,
                });
                let t = items.len() - 1;
                ix.inherent.entry(c.clone()).or_default().push(t);
                t
            }
        };
        impl_of_mut(&mut items[target]).items.push(own);
    }
    Ok(())
}

/// The method `m` of `class`: (item, position, derived).
fn find_method(
    items: &[Decl],
    ix: &ImplIndex,
    class: &str,
    m: &str,
) -> Option<(usize, usize, bool)> {
    for i in ix.all(class) {
        if let Some(p) = impl_of(&items[i]).items.iter().position(|f| f.name == m) {
            return Some((i, p, is_derived(&items[i])));
        }
    }
    None
}

fn mentions_self(f: &Function) -> bool {
    let has = |t: &Type| render(t, "\u{0}").contains('\u{0}');
    f.params.iter().skip(1).any(|p| has(&p.ty)) || f.ret.as_ref().is_some_and(has)
}

/// Whether `g` (on class `d`) can stand in for `f` (on class `c`): the same
/// parameters, and a return type that is the same or a subclass of it.
fn compatible(
    f: &Function,
    c: &str,
    g: &Function,
    d: &str,
    is_sub: &dyn Fn(&str, &str) -> bool,
) -> bool {
    if f.params.len() != g.params.len() || f.generics.len() != g.generics.len() {
        return false;
    }
    // Compare method type parameters by position, so `f[T]` matches `f[U]`.
    let renamed;
    let g = if f
        .generics
        .iter()
        .zip(&g.generics)
        .any(|(a, b)| a.name != b.name)
    {
        let subst: HashMap<String, Type> = g
            .generics
            .iter()
            .zip(&f.generics)
            .map(|(b, a)| {
                let sp = g.span.clone();
                let ty = Type {
                    kind: TypeKind::Path(class_path(&a.name, &sp)),
                    span: sp,
                };
                (b.name.clone(), ty)
            })
            .collect();
        let mut h = g.clone();
        Respan::new(crate::span::next_copy_id(), &subst).function(&mut h);
        renamed = h;
        &renamed
    } else {
        g
    };
    let same_params = f
        .params
        .iter()
        .zip(&g.params)
        .skip(1)
        .all(|(a, b)| render(&a.ty, c) == render(&b.ty, d));
    let unit = |t: &Option<Type>| t.as_ref().is_none_or(|t| matches!(t.kind, TypeKind::Unit));
    let ret_ok = match (&f.ret, &g.ret) {
        _ if unit(&f.ret) && unit(&g.ret) => true,
        (Some(a), Some(b)) => {
            let (ra, rb) = (render(a, c), render(b, d));
            ra == rb || is_sub(&rb, &ra)
        }
        _ => false,
    };
    same_params && ret_ok
}

/// Builds dispatcher code; every node gets its own span.
struct Mk {
    base: Span,
}

impl Mk {
    fn sp(&self) -> Span {
        self.base.in_copy(crate::span::next_copy_id())
    }

    fn e(&self, kind: ExprKind) -> Expr {
        Expr {
            kind,
            span: self.sp(),
        }
    }

    fn ident(&self, name: &str) -> Expr {
        self.e(ExprKind::Ident {
            name: name.to_string(),
            generics: Vec::new(),
        })
    }

    fn class_ty(&self, name: &str) -> Type {
        let sp = self.sp();
        Type {
            kind: TypeKind::Path(class_path(name, &sp)),
            span: sp,
        }
    }

    fn stmt(&self, kind: StmtKind) -> Stmt {
        Stmt {
            kind,
            span: self.sp(),
        }
    }

    fn ret(&self, call: Expr, unit: bool) -> Vec<Stmt> {
        if unit {
            vec![
                self.stmt(StmtKind::Expr(call)),
                self.stmt(StmtKind::Return(None)),
            ]
        } else {
            vec![self.stmt(StmtKind::Return(Some(call)))]
        }
    }

    fn block(&self, stmts: Vec<Stmt>) -> Block {
        Block {
            stmts,
            trailing: None,
            span: self.sp(),
        }
    }
}

/// Classes in one module whose first name after `:` is not a trait the
/// module or the standard library declares, so it may be a base class.
pub fn maybe_subclasses(items: &[Decl], std_traits: &HashSet<String>) -> HashSet<String> {
    let traits: HashSet<&str> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Trait(t) => Some(t.name.as_str()),
            _ => None,
        })
        .collect();
    // Names imported from local modules may be classes, whatever they are
    // called.
    let mut imported: HashSet<&str> = HashSet::new();
    let mut local_modules: HashSet<&str> = HashSet::new();
    for d in items {
        let DeclKind::Import(im) = &d.kind else {
            continue;
        };
        let crate::ast::ImportSource::Quoted(path) = &im.source else {
            continue;
        };
        if im.selectors.is_empty() {
            let stem = path.trim_end_matches(".rv").rsplit(['/', '\\']).next();
            if let Some(a) = im.alias.as_deref().or(stem) {
                local_modules.insert(a);
            }
        }
        imported.extend(im.selectors.iter().map(|s| s.local()));
    }
    let mut seen = HashSet::new();
    let mut out = HashSet::new();
    for d in items {
        let DeclKind::Impl(im) = &d.kind else {
            continue;
        };
        let (true, Some(class)) = (im.from_class, &im.for_type) else {
            continue;
        };
        let Some(c) = class.segments.last() else {
            continue;
        };
        if !seen.insert(c.name.clone()) {
            continue;
        }
        let listed = render_path(&im.trait_or_type);
        let is_trait = match im.trait_or_type.segments.as_slice() {
            [one] if imported.contains(one.name.as_str()) => false,
            [one] => traits.contains(one.name.as_str()) || std_traits.contains(&one.name),
            [first, .., last] if !local_modules.contains(first.name.as_str()) => {
                std_traits.contains(&listed) || std_traits.contains(&last.name)
            }
            _ => false,
        };
        if !is_trait {
            out.insert(c.name.clone());
        }
    }
    out
}

/// The module classes held back by [`maybe_subclasses`], now that
/// inheritance has filled in their fields: each as a copy under its short
/// name with its derives (explicit and implicit), for derive expansion, with
/// its namespaced name. The originals lose their
/// derives so the program-wide pass does not expand them again.
pub fn deferred_derives(
    items: &mut [Decl],
    deferred: &[Span],
    known: &crate::resolve::derive::TraitTable,
) -> Vec<(Decl, String)> {
    if deferred.is_empty() {
        return Vec::new();
    }
    let idxs: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, d)| matches!(&d.kind, DeclKind::Struct(s) if deferred.contains(&s.name_span)))
        .map(|(i, _)| i)
        .collect();
    let classes: HashSet<String> = idxs
        .iter()
        .filter_map(|&i| match &items[i].kind {
            DeclKind::Struct(s) => Some(short(&s.name).to_string()),
            _ => None,
        })
        .collect();
    let mut tmp: Vec<Decl> = idxs.iter().map(|&i| items[i].clone()).collect();
    for d in items.iter() {
        if let DeclKind::Impl(im) = &d.kind {
            let target = im.for_type.as_ref().unwrap_or(&im.trait_or_type);
            if target
                .segments
                .last()
                .is_some_and(|s| classes.contains(short(&s.name)))
            {
                tmp.push(d.clone());
            }
        }
    }
    crate::resolve::derive::add_implicit_derives(&mut tmp, known);
    tmp.truncate(idxs.len());
    let mut out = Vec::new();
    for (mut d, &i) in tmp.into_iter().zip(&idxs) {
        if let (DeclKind::Struct(copy), DeclKind::Struct(orig)) = (&mut d.kind, &mut items[i].kind)
        {
            orig.derives.clear();
            let full = std::mem::replace(&mut copy.name, short(&orig.name).to_string());
            out.push((d, full));
        }
    }
    out
}
