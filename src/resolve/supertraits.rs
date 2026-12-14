//! Supertraits: `trait Greeter: Named { ... }`.
//!
//! [`fold`] copies each supertrait's members into the trait (supertrait
//! members first, so a `dyn Greeter` vtable starts with `Named`'s slots and
//! converts to `dyn Named` as is), and adds the supertraits to every generic
//! bound that names the trait. [`sync_impls`] makes every implementer of the
//! trait implement its supertraits too, sharing the method bodies.

use std::collections::{HashMap, HashSet};

use crate::ast::respan::Respan;
use crate::ast::{Decl, DeclKind, Function, GenericParam, Impl, Trait, Type, TypePath};
use crate::error::{RavenError, ResolveError};

type FileKey = std::sync::Arc<std::path::PathBuf>;

fn err(msg: String, span: &crate::span::Span) -> RavenError {
    RavenError::resolve(ResolveError::Other(msg), span.clone())
}

fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn joined(p: &TypePath) -> String {
    p.segments
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

struct Traits {
    index: HashMap<String, usize>,
    imports: HashMap<FileKey, HashMap<String, String>>,
}

impl Traits {
    fn build(items: &[Decl]) -> Traits {
        let mut t = Traits {
            index: HashMap::new(),
            imports: HashMap::new(),
        };
        for (i, d) in items.iter().enumerate() {
            match &d.kind {
                DeclKind::Trait(tr) => {
                    t.index.insert(tr.name.clone(), i);
                }
                DeclKind::Import(im) => {
                    let m = t.imports.entry(d.span.file.clone()).or_default();
                    for sel in &im.selectors {
                        m.insert(sel.local().to_string(), sel.name.clone());
                    }
                }
                _ => {}
            }
        }
        t
    }

    /// The trait `path` names from `file`.
    fn resolve(&self, path: &TypePath, file: &FileKey) -> Option<String> {
        let full = joined(path);
        if self.index.contains_key(&full) {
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
        if self.index.contains_key(want) {
            return Some(want.clone());
        }
        let mut found = self.index.keys().filter(|k| short(k) == want);
        match (found.next(), found.next()) {
            (Some(k), None) => Some(k.clone()),
            _ => None,
        }
    }
}

fn trait_of(d: &Decl) -> &Trait {
    match &d.kind {
        DeclKind::Trait(t) => t,
        _ => unreachable!("trait index points at a trait"),
    }
}

/// A supertrait path with the trait's own type parameters replaced by
/// `args` (`trait B[T]: A[T]` used as `B[int]` needs `A[int]`).
fn instantiate(path: &TypePath, generics: &[GenericParam], args: &[Type]) -> TypePath {
    let subst: HashMap<String, Type> = generics
        .iter()
        .map(|g| g.name.clone())
        .zip(args.iter().cloned())
        .collect();
    let mut p = path.clone();
    Respan::new(crate::span::next_copy_id(), &subst).path(&mut p);
    p
}

/// Fold supertrait members into each trait and widen generic bounds.
pub fn fold(items: &mut [Decl]) -> Result<(), RavenError> {
    if !items
        .iter()
        .any(|d| matches!(&d.kind, DeclKind::Trait(t) if !t.supertraits.is_empty()))
    {
        return Ok(());
    }
    let traits = Traits::build(items);

    // Resolve each trait's direct supertraits to (name, path as written).
    let mut direct: HashMap<String, Vec<(String, TypePath)>> = HashMap::new();
    for d in items.iter() {
        let DeclKind::Trait(t) = &d.kind else {
            continue;
        };
        let mut list = Vec::new();
        for p in &t.supertraits {
            let Some(name) = traits.resolve(p, &d.span.file) else {
                return Err(err(format!("cannot find trait `{}`", joined(p)), &p.span));
            };
            if name == t.name {
                return Err(err(format!("trait `{}` lists itself", t.name), &p.span));
            }
            list.push((name, p.clone()));
        }
        if !list.is_empty() {
            direct.insert(t.name.clone(), list);
        }
    }

    // Order traits so a supertrait is folded before the traits that list it.
    let mut order: Vec<String> = Vec::new();
    let mut state: HashMap<String, u8> = HashMap::new();
    fn visit(
        n: &str,
        direct: &HashMap<String, Vec<(String, TypePath)>>,
        state: &mut HashMap<String, u8>,
        order: &mut Vec<String>,
    ) -> Result<(), String> {
        match state.get(n) {
            Some(2) => return Ok(()),
            Some(1) => return Err(n.to_string()),
            _ => {}
        }
        state.insert(n.to_string(), 1);
        for (s, _) in direct.get(n).map(|v| v.as_slice()).unwrap_or(&[]) {
            visit(s, direct, state, order)?;
        }
        state.insert(n.to_string(), 2);
        order.push(n.to_string());
        Ok(())
    }
    let mut names: Vec<&String> = direct.keys().collect();
    names.sort();
    for n in names {
        if let Err(cycle) = visit(n, &direct, &mut state, &mut order) {
            let span = trait_of(&items[traits.index[&cycle]]).span.clone();
            return Err(err(
                format!(
                    "trait `{}` extends itself through its supertraits",
                    short(&cycle)
                ),
                &span,
            ));
        }
    }

    // Transitive supertraits, as paths in terms of each trait's parameters.
    let mut all_supers: HashMap<String, Vec<TypePath>> = HashMap::new();
    for name in &order {
        let Some(list) = direct.get(name) else {
            continue;
        };
        let ti = traits.index[name];
        let mut members: Vec<Function> = Vec::new();
        let mut supers: Vec<TypePath> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (sname, spath) in list {
            let st = trait_of(&items[traits.index[sname]]).clone();
            let args = spath
                .segments
                .last()
                .map(|s| s.generics.clone())
                .unwrap_or_default();
            let subst: HashMap<String, Type> = st
                .generics
                .iter()
                .map(|g| g.name.clone())
                .zip(args.iter().cloned())
                .collect();
            let mut resolved = spath.clone();
            if let Some(seg) = resolved.segments.last_mut() {
                seg.name = sname.clone();
            }
            resolved.segments.drain(..resolved.segments.len() - 1);
            if seen.insert(joined(&resolved)) {
                supers.push(resolved);
            }
            for inner in all_supers.get(sname).cloned().unwrap_or_default() {
                let p = instantiate(&inner, &st.generics, &args);
                if seen.insert(joined(&p)) {
                    supers.push(p);
                }
            }
            for m in &st.members {
                if members.iter().any(|f| f.name == m.name) {
                    continue;
                }
                let mut f = m.clone();
                Respan::new(crate::span::next_copy_id(), &subst).function(&mut f);
                members.push(f);
            }
        }
        if let DeclKind::Trait(t) = &mut items[ti].kind {
            let own = std::mem::take(&mut t.members);
            let mut folded = Vec::with_capacity(members.len() + own.len());
            let mut rest = Vec::new();
            for m in own {
                match members.iter().position(|f| f.name == m.name) {
                    Some(p) => members[p] = m,
                    None => rest.push(m),
                }
            }
            folded.append(&mut members);
            folded.append(&mut rest);
            t.members = folded;
            t.supertraits = supers.clone();
        }
        all_supers.insert(name.clone(), supers);
    }

    // `[T: Greeter]` also bounds `T` by `Named`.
    let generics_of: HashMap<String, Vec<GenericParam>> = all_supers
        .keys()
        .map(|n| {
            (
                n.clone(),
                trait_of(&items[traits.index[n]]).generics.clone(),
            )
        })
        .collect();
    for d in items.iter_mut() {
        let file = d.span.file.clone();
        let fix = |gs: &mut Vec<GenericParam>| {
            for g in gs {
                let mut extra = Vec::new();
                for b in &g.bounds {
                    let Some(name) = traits.resolve(b, &file) else {
                        continue;
                    };
                    let Some(supers) = all_supers.get(&name) else {
                        continue;
                    };
                    let args = b
                        .segments
                        .last()
                        .map(|s| s.generics.clone())
                        .unwrap_or_default();
                    for s in supers {
                        extra.push(instantiate(s, &generics_of[&name], &args));
                    }
                }
                for e in extra {
                    if !g.bounds.iter().any(|b| joined(b) == joined(&e)) {
                        g.bounds.push(e);
                    }
                }
            }
        };
        match &mut d.kind {
            DeclKind::Function(f) => fix(&mut f.generics),
            DeclKind::Impl(im) => {
                fix(&mut im.generics);
                for f in &mut im.items {
                    fix(&mut f.generics);
                }
            }
            DeclKind::Struct(s) => fix(&mut s.generics),
            DeclKind::Enum(e) => fix(&mut e.generics),
            DeclKind::Trait(t) => {
                fix(&mut t.generics);
                for f in &mut t.members {
                    fix(&mut f.generics);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// A type path as text with the impl's own type parameters made anonymous,
/// so `Box[T]` in one impl matches `Box[U]` in another.
fn type_key(p: &TypePath, generics: &[GenericParam]) -> String {
    fn ty(t: &Type, gs: &[GenericParam]) -> String {
        match &t.kind {
            crate::ast::TypeKind::Path(p) => path(p, gs),
            crate::ast::TypeKind::Optional(i) => format!("{}?", ty(i, gs)),
            crate::ast::TypeKind::Dyn(p) => format!("dyn {}", path(p, gs)),
            crate::ast::TypeKind::Unit => "()".into(),
            crate::ast::TypeKind::Function { params, ret } => {
                let ps: Vec<String> = params.iter().map(|x| ty(x, gs)).collect();
                format!("fun({})->{}", ps.join(","), ty(ret, gs))
            }
        }
    }
    fn path(p: &TypePath, gs: &[GenericParam]) -> String {
        p.segments
            .iter()
            .map(|s| {
                let name = match gs.iter().position(|g| g.name == s.name) {
                    Some(i) if p.segments.len() == 1 => format!("?{i}"),
                    _ => s.name.clone(),
                };
                if s.generics.is_empty() {
                    name
                } else {
                    let a: Vec<String> = s.generics.iter().map(|x| ty(x, gs)).collect();
                    format!("{name}[{}]", a.join(","))
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    }
    path(p, generics)
}

fn copy_fn(f: &Function) -> Function {
    let mut g = f.clone();
    Respan::new(crate::span::next_copy_id(), &HashMap::new()).function(&mut g);
    g
}

/// Make every implementer of a trait with supertraits implement them, with
/// the same method bodies in both impls. A missing supertrait impl is made
/// from the methods the trait's impl defines.
pub fn sync_impls(items: &mut Vec<Decl>) -> Result<(), RavenError> {
    let traits = Traits::build(items);
    let supers: HashMap<String, (Vec<GenericParam>, Vec<TypePath>)> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Trait(t) if !t.supertraits.is_empty() => {
                Some((t.name.clone(), (t.generics.clone(), t.supertraits.clone())))
            }
            _ => None,
        })
        .collect();
    if supers.is_empty() {
        return Ok(());
    }
    let members = |items: &[Decl], name: &str| -> Vec<String> {
        traits
            .index
            .get(name)
            .map(|&i| {
                trait_of(&items[i])
                    .members
                    .iter()
                    .map(|m| m.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    // (trait, implementing type) -> impl index.
    let mut by_key: HashMap<(String, String), usize> = HashMap::new();
    let mut wanted: Vec<usize> = Vec::new();
    for (i, d) in items.iter().enumerate() {
        let DeclKind::Impl(im) = &d.kind else {
            continue;
        };
        let Some(t) = &im.for_type else {
            continue;
        };
        let Some(name) = traits.resolve(&im.trait_or_type, &d.span.file) else {
            continue;
        };
        if supers.contains_key(&name) {
            wanted.push(i);
        }
        by_key.insert((name, type_key(t, &im.generics)), i);
    }
    for i in wanted {
        let (imp, file) = match &items[i].kind {
            DeclKind::Impl(im) => (im.clone(), items[i].span.file.clone()),
            _ => unreachable!(),
        };
        let name = traits
            .resolve(&imp.trait_or_type, &file)
            .expect("resolved above");
        let for_ty = imp.for_type.clone().expect("trait impl");
        let key = type_key(&for_ty, &imp.generics);
        let (tgen, list) = &supers[&name];
        let args = imp
            .trait_or_type
            .segments
            .last()
            .map(|s| s.generics.clone())
            .unwrap_or_default();
        for sp in list {
            let sp = instantiate(sp, tgen, &args);
            let sname = joined(&sp);
            let smembers = members(items, &sname);
            match by_key.get(&(sname.clone(), key.clone())).copied() {
                None => {
                    let fns: Vec<Function> = imp
                        .items
                        .iter()
                        .filter(|f| smembers.contains(&f.name))
                        .map(copy_fn)
                        .collect();
                    let mut path = sp.clone();
                    let mut target = for_ty.clone();
                    let none = HashMap::new();
                    let r = Respan::new(crate::span::next_copy_id(), &none);
                    r.path(&mut path);
                    r.path(&mut target);
                    let span = items[i].span.in_copy(crate::span::next_copy_id());
                    items.push(Decl {
                        kind: DeclKind::Impl(Impl {
                            generics: imp.generics.clone(),
                            trait_or_type: path,
                            for_type: Some(target),
                            items: fns,
                            from_class: true,
                            span: span.clone(),
                        }),
                        span,
                    });
                    by_key.insert((sname, key.clone()), items.len() - 1);
                }
                Some(j) => {
                    let have_i: Vec<Function> = match &items[i].kind {
                        DeclKind::Impl(im) => im.items.clone(),
                        _ => unreachable!(),
                    };
                    let have_j: Vec<Function> = match &items[j].kind {
                        DeclKind::Impl(im) => im.items.clone(),
                        _ => unreachable!(),
                    };
                    for m in &smembers {
                        let in_i = have_i.iter().find(|f| &f.name == m);
                        let in_j = have_j.iter().find(|f| &f.name == m);
                        match (in_i, in_j) {
                            (None, Some(f)) => {
                                if let DeclKind::Impl(im) = &mut items[i].kind {
                                    im.items.push(copy_fn(f));
                                }
                            }
                            (Some(f), None) => {
                                if let DeclKind::Impl(im) = &mut items[j].kind {
                                    im.items.push(copy_fn(f));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
