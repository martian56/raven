//! Supertraits: `trait Greeter: Named { ... }`.
//!
//! [`fold`] copies each supertrait's members into the trait (supertrait
//! members first, so a `dyn Greeter` vtable starts with `Named`'s slots and
//! converts to `dyn Named` as is), and adds the supertraits to every generic
//! bound that names the trait. [`sync_impls`] makes every implementer of the
//! trait implement its supertraits too, sharing the method bodies.

use std::collections::{HashMap, HashSet};

use crate::ast::respan::Respan;
use crate::ast::{
    Decl, DeclKind, Function, GenericParam, Impl, ImportSource, Trait, Type, TypeKind, TypePath,
};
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
    /// Per file, the names whole-module imports bind.
    modules: HashMap<FileKey, HashSet<String>>,
}

impl Traits {
    fn build(items: &[Decl]) -> Traits {
        let mut t = Traits {
            index: HashMap::new(),
            imports: HashMap::new(),
            modules: HashMap::new(),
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
                    if im.selectors.is_empty() {
                        let bound = im.alias.clone().or_else(|| match &im.source {
                            ImportSource::Std(segs) => segs.last().cloned(),
                            ImportSource::Quoted(path) => path
                                .trim_end_matches(".rv")
                                .rsplit(['/', '\\'])
                                .next()
                                .map(str::to_string),
                        });
                        if let Some(b) = bound {
                            t.modules.entry(d.span.file.clone()).or_default().insert(b);
                        }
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
        // `m.A` with no `m` imported here (a merged module's imports are
        // gone) can only name a trait merged from another module, never a
        // plain one of this file.
        if let [module, .., last] = path.segments.as_slice() {
            if !self
                .modules
                .get(file)
                .is_some_and(|m| m.contains(&module.name))
            {
                let mut found = self
                    .index
                    .keys()
                    .filter(|k| k.contains('.') && short(k) == last.name);
                return match (found.next(), found.next()) {
                    (Some(k), None) => Some(k.clone()),
                    _ => None,
                };
            }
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
            let want = trait_of(&items[traits.index[&name]]).generics.len();
            let given = p.segments.last().map_or(0, |s| s.generics.len());
            if want != given {
                return Err(err(
                    format!(
                        "trait `{}` takes {want} type argument(s), but {given} were given",
                        short(&name)
                    ),
                    &p.span,
                ));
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
        // Supertrait name to the application already listed.
        let mut seen: HashMap<String, String> = HashMap::new();
        let tname = short(name).to_string();
        let mut add = |p: TypePath, supers: &mut Vec<TypePath>| -> Result<(), RavenError> {
            let key = type_key(&p, &[]);
            match seen.get(&joined(&p)) {
                Some(k) if *k == key => Ok(()),
                Some(k) => Err(err(
                    format!(
                        "trait `{tname}` extends both `{}` and `{}`; a trait can extend only one application of a generic trait",
                        shown(k),
                        shown(&key)
                    ),
                    &p.span,
                )),
                None => {
                    seen.insert(joined(&p), key);
                    supers.push(p);
                    Ok(())
                }
            }
        };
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
            add(resolved, &mut supers)?;
            for inner in all_supers.get(sname).cloned().unwrap_or_default() {
                add(instantiate(&inner, &st.generics, &args), &mut supers)?;
            }
            for m in &st.members {
                if members.iter().any(|f| f.name == m.name) {
                    continue;
                }
                let mut f = m.clone();
                let subst = unshadowed(&subst, m);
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
                    Some(p) if !same_signature(&members[p], &m) => {
                        return Err(err(
                            format!(
                                "`{}.{}` has a different signature from the supertrait method it redeclares",
                                short(&t.name),
                                m.name
                            ),
                            &m.span,
                        ));
                    }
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
    let mut error: Option<RavenError> = None;
    for d in items.iter_mut() {
        let file = d.span.file.clone();
        let mut fix = |gs: &mut Vec<GenericParam>| {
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
                    let key = type_key(&e, &[]);
                    match g
                        .bounds
                        .iter()
                        .find(|b| short(&joined(b)) == short(&joined(&e)))
                    {
                        Some(b) if type_key(b, &[]) != key && error.is_none() => {
                            error = Some(err(
                                format!(
                                    "`{}` is bounded by `{}` and, through a supertrait, by `{}`; a type parameter can have only one application of a generic trait",
                                    g.name,
                                    shown(&type_key(b, &[])),
                                    shown(&key)
                                ),
                                &g.span,
                            ));
                        }
                        Some(_) => {}
                        None => g.bounds.push(e),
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
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// `subst` without the names `f` declares as its own type parameters.
fn unshadowed(subst: &HashMap<String, Type>, f: &Function) -> HashMap<String, Type> {
    let mut s = subst.clone();
    for g in &f.generics {
        s.remove(&g.name);
    }
    s
}

/// Whether two declarations of one trait method agree, comparing method
/// type parameters by position.
fn same_signature(a: &Function, b: &Function) -> bool {
    let key = |t: &Option<Type>, gs: &[GenericParam]| match t {
        None => "()".to_string(),
        Some(t) => ty_key(t, gs),
    };
    a.params.len() == b.params.len()
        && a.generics.len() == b.generics.len()
        && a.params.iter().zip(&b.params).all(|(x, y)| {
            (x.name == "self") == (y.name == "self")
                && (x.name == "self" || ty_key(&x.ty, &a.generics) == ty_key(&y.ty, &b.generics))
        })
        && key(&a.ret, &a.generics) == key(&b.ret, &b.generics)
}

fn ty_key(t: &Type, gs: &[GenericParam]) -> String {
    match &t.kind {
        TypeKind::Path(p) => type_key(p, gs),
        TypeKind::Optional(i) => format!("Option[{}]", ty_key(i, gs)),
        TypeKind::Dyn(p) => format!("dyn {}", type_key(p, gs)),
        TypeKind::Unit => "()".into(),
        TypeKind::Function { params, ret } => {
            let ps: Vec<String> = params.iter().map(|x| ty_key(x, gs)).collect();
            format!("fun({})->{}", ps.join(","), ty_key(ret, gs))
        }
    }
}

/// A type path as text with the impl's own type parameters made anonymous,
/// so `Box[T]` in one impl matches `Box[U]` in another.
fn type_key(p: &TypePath, generics: &[GenericParam]) -> String {
    p.segments
        .iter()
        .map(|s| {
            let name = match generics.iter().position(|g| g.name == s.name) {
                Some(i) if p.segments.len() == 1 => format!("?{i}"),
                _ => s.name.clone(),
            };
            if s.generics.is_empty() {
                name
            } else {
                let a: Vec<String> = s.generics.iter().map(|x| ty_key(x, generics)).collect();
                format!("{name}[{}]", a.join(","))
            }
        })
        .collect::<Vec<_>>()
        .join(".")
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
        let list: Vec<TypePath> = list.iter().map(|sp| instantiate(sp, tgen, &args)).collect();
        // Share with the supertrait impls that exist first, so a method one
        // of them provides reaches the impls made below.
        for sp in &list {
            let sname = joined(sp);
            let Some(j) = by_key.get(&(sname.clone(), key.clone())).copied() else {
                continue;
            };
            let (jimp, jfile) = match &items[j].kind {
                DeclKind::Impl(im) => (im.clone(), items[j].span.file.clone()),
                _ => unreachable!(),
            };
            let have = type_key(sp, &imp.generics);
            let mut written = jimp.trait_or_type.clone();
            if let Some(n) = traits.resolve(&written, &jfile) {
                if let Some(seg) = written.segments.last_mut() {
                    seg.name = n;
                }
                written.segments.drain(..written.segments.len() - 1);
            }
            if type_key(&written, &jimp.generics) != have {
                return Err(err(
                    format!(
                        "`{}` implements `{}`, but `{}` needs `{}`; a type can implement only one application of a generic trait",
                        shown(&type_key(&for_ty, &[])),
                        shown(&type_key(&jimp.trait_or_type, &[])),
                        short(&name),
                        shown(&type_key(sp, &[])),
                    ),
                    &items[i].span,
                ));
            }
            // The impls' own type parameters, matched by position.
            let to_i = rename(&jimp.generics, &imp.generics);
            let to_j = rename(&imp.generics, &jimp.generics);
            let have_i = impl_items(&items[i]);
            for m in members(items, &sname) {
                let in_i = have_i.iter().find(|f| f.name == m);
                let in_j = jimp.items.iter().find(|f| f.name == m);
                match (in_i, in_j) {
                    (None, Some(f)) => {
                        let g = copy_renamed(f, &to_i);
                        if let DeclKind::Impl(im) = &mut items[i].kind {
                            im.items.push(g);
                        }
                    }
                    (Some(f), None) => {
                        let g = copy_renamed(f, &to_j);
                        if let DeclKind::Impl(im) = &mut items[j].kind {
                            im.items.push(g);
                        }
                    }
                    _ => {}
                }
            }
        }
        for sp in &list {
            let sname = joined(sp);
            if by_key.contains_key(&(sname.clone(), key.clone())) {
                continue;
            }
            let smembers = members(items, &sname);
            let fns: Vec<Function> = impl_items(&items[i])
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
    }
    Ok(())
}

fn impl_items(d: &Decl) -> Vec<Function> {
    match &d.kind {
        DeclKind::Impl(im) => im.items.clone(),
        _ => unreachable!("impl index points at an impl"),
    }
}

/// Type parameter renames from one impl's parameters to another's, by
/// position; empty when they are spelled the same.
fn rename(from: &[GenericParam], to: &[GenericParam]) -> HashMap<String, Type> {
    from.iter()
        .zip(to)
        .filter(|(a, b)| a.name != b.name)
        .map(|(a, b)| {
            let sp = b.span.clone();
            let ty = Type {
                kind: TypeKind::Path(TypePath {
                    segments: vec![crate::ast::TypePathSegment {
                        name: b.name.clone(),
                        generics: Vec::new(),
                        span: sp.clone(),
                    }],
                    span: sp.clone(),
                }),
                span: sp,
            };
            (a.name.clone(), ty)
        })
        .collect()
}

fn copy_renamed(f: &Function, subst: &HashMap<String, Type>) -> Function {
    let mut g = f.clone();
    let subst = unshadowed(subst, f);
    Respan::new(crate::span::next_copy_id(), &subst).function(&mut g);
    g
}

/// Builtin type names as they are written.
fn shown(s: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        out.push_str(match word.as_str() {
            "Int" => "int",
            "Float" => "float",
            "Bool" => "bool",
            "String" => "str",
            "Char" => "char",
            "List" => "list",
            "Map" => "dict",
            "Set" => "set",
            w => w,
        });
        word.clear();
    };
    for c in s.chars() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}
