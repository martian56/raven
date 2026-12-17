//! Expansion of `class` bodies, constructor calls, named and default
//! arguments, and field defaults, run on the merged item list.

use std::collections::HashMap;

use crate::ast::respan::Respan;
use crate::ast::visit;
use crate::ast::{
    Arg, Block, Decl, DeclKind, Expr, ExprKind, FieldInit, Function, ImportSource, Param, Stmt,
    StmtKind, StructField,
};
use crate::error::{RavenError, ResolveError};

pub fn expand(items: &mut [Decl]) -> Result<(), RavenError> {
    drop_shadowed_bundled_methods(items);
    distribute_class_methods(items);
    expand_calls(items, true)
}

/// Expand constructor calls and named arguments. With `strict` unset (a
/// single module before merging), calls it cannot resolve are left for the
/// whole-program pass.
pub fn expand_calls(items: &mut [Decl], strict: bool) -> Result<(), RavenError> {
    let mut scope = Visible::build(items);
    if strict {
        scope.expand_defaults();
    }
    let mut error: Option<RavenError> = None;
    for decl in items.iter_mut() {
        let file = decl.span.file.clone();
        // A module-level initializer (`let ORIGIN = Point(0, 0)`, or a
        // tuple, which desugars to a `TupleN(...)` call) is expanded too.
        let mut init = |e: &mut Expr| {
            let locals = init_locals(e);
            let types = Receivers::default();
            visit::expr(e, &mut |x: &mut Expr| {
                if error.is_some() {
                    return;
                }
                if let Err(err) = rewrite(x, &scope, &file, &locals, &types, strict) {
                    error = Some(err);
                }
            });
        };
        match &mut decl.kind {
            DeclKind::Let(l) => {
                if let Some(e) = l.init.as_mut() {
                    init(e);
                }
            }
            DeclKind::Const(c) => init(&mut c.value),
            _ => {}
        }
        let mut each = |func: &mut Function, self_class: Option<&String>| {
            let (locals, bindings) = local_bindings(func, strict);
            let types = if strict {
                Receivers::of(func, bindings, self_class)
            } else {
                Receivers::default()
            };
            visit::exprs_in_fn(func, &mut |e: &mut Expr| {
                if error.is_some() {
                    return;
                }
                if let Err(err) = rewrite(e, &scope, &file, &locals, &types, strict) {
                    error = Some(err);
                }
            });
        };
        match &mut decl.kind {
            DeclKind::Function(f) => each(f, None),
            // An implicit Eq, Hash or ToString impl is built as core AST with
            // nothing to rewrite.
            DeclKind::Impl(i) if super::derive::is_implicit_span(&i.span) => {}
            DeclKind::Impl(i) => {
                let class = impl_class(i);
                for f in &mut i.items {
                    each(f, class.as_ref());
                }
            }
            DeclKind::Trait(t) => t.members.iter_mut().for_each(|f| each(f, None)),
            _ => {}
        }
    }
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

type FileKey = std::sync::Arc<std::path::PathBuf>;
type VariantFields = HashMap<String, Vec<StructField>>;

/// Which classes and default-argument functions each file can name.
struct Visible {
    /// Declarations by name, with the file each is declared in.
    structs: HashMap<String, Vec<(FileKey, Vec<StructField>)>>,
    funcs: HashMap<String, Vec<(FileKey, Vec<Param>)>>,
    /// Per enum, its named-field variants and their fields.
    variants: HashMap<String, Vec<(FileKey, VariantFields)>>,
    /// Per file, local name to imported name from its selector imports, with
    /// the namespace prefix of the module it comes from when known.
    imports: HashMap<FileKey, HashMap<String, (String, Option<String>)>>,
    /// Classes, enums, and module globals by merged name, with the files
    /// declaring them, so `m.Kind.A` and `m.LIMIT` can name them through an
    /// alias.
    members: HashMap<String, Vec<(FileKey, bool)>>,
    /// Every top-level name each file declares.
    declared: HashMap<FileKey, std::collections::HashSet<String>>,
    /// Method parameters (without `self`) by method name, over every impl in
    /// the program. Methods are called on values whose type is not known
    /// here, so defaults and named arguments apply only when every method of
    /// that name agrees.
    methods: HashMap<String, Vec<MethodSig>>,
    /// Trait method parameters (without `self`) by method name, with the
    /// trait, for calls on a generic or trait-typed receiver.
    trait_methods: HashMap<String, Vec<(String, Vec<Param>)>>,
    /// Per file, the names bound by whole-module imports (`import std.time`,
    /// `import "./geo" as g`). Only these can qualify a class as `g.Point`.
    module_aliases: HashMap<FileKey, std::collections::HashSet<String>>,
    /// Per file, what each whole-module import alias names, so `m.f(...)`
    /// can fill `f`'s defaults.
    module_sources: HashMap<FileKey, HashMap<String, ImportSource>>,
    /// Classes that list a name after `:` that is not a trait declared here.
    /// It may be a base class, whose fields are added once modules merge, so
    /// a single-module pass leaves their constructor calls alone.
    pending: std::collections::HashSet<String>,
    /// Defaults that [`Visible::expand_defaults`] could not expand, which a
    /// call still expands where it copies them in.
    raw_defaults: std::collections::HashSet<(FileKey, usize, usize)>,
}

/// Whether `e` holds anything [`rewrite`] may change.
fn needs_rewrite(e: &Expr) -> bool {
    let mut found = false;
    let mut copy = e.clone();
    visit::expr(&mut copy, &mut |x: &mut Expr| {
        found |= matches!(
            x.kind,
            ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::Field { .. }
                | ExprKind::StructLit { .. }
        );
    });
    found
}

/// A span with its copy id cleared, so a copy of a default matches it.
fn span_key(s: &crate::span::Span) -> (FileKey, usize, usize) {
    let o = s.in_copy(0);
    (o.file, o.start, o.end)
}

impl Visible {
    /// Expand the calls inside cached parameter and field defaults, since a
    /// default copied into a call is not visited again.
    fn expand_defaults(&mut self) {
        let raw = std::cell::RefCell::new(Vec::new());
        let expand = |scope: &Visible, d: &Expr| -> Option<Expr> {
            if !needs_rewrite(d) {
                return None;
            }
            let file = d.span.file.clone();
            let locals = init_locals(d);
            let plain = Receivers::default();
            let mut copy = d.clone();
            let mut ok = true;
            visit::expr(&mut copy, &mut |y: &mut Expr| {
                ok = ok && rewrite(y, scope, &file, &locals, &plain, true).is_ok();
            });
            if !ok {
                raw.borrow_mut().push(span_key(&d.span));
            }
            ok.then_some(copy)
        };
        let params = |scope: &Visible, ps: &[Param]| -> Vec<(usize, Expr)> {
            ps.iter()
                .enumerate()
                .filter_map(|(i, p)| Some((i, expand(scope, p.default.as_ref()?)?)))
                .collect()
        };
        let mut funcs = Vec::new();
        for (k, v) in &self.funcs {
            for (j, (_, ps)) in v.iter().enumerate() {
                for (i, e) in params(self, ps) {
                    funcs.push((k.clone(), j, i, e));
                }
            }
        }
        let mut methods = Vec::new();
        for (k, v) in &self.methods {
            for (j, sig) in v.iter().enumerate() {
                for (i, e) in params(self, &sig.params) {
                    methods.push((k.clone(), j, i, e));
                }
            }
        }
        let mut traits = Vec::new();
        for (k, v) in &self.trait_methods {
            for (j, (_, ps)) in v.iter().enumerate() {
                for (i, e) in params(self, ps) {
                    traits.push((k.clone(), j, i, e));
                }
            }
        }
        let mut fields = Vec::new();
        for (k, v) in &self.structs {
            for (j, (_, fs)) in v.iter().enumerate() {
                for (i, f) in fs.iter().enumerate() {
                    if let Some(e) = f.default.as_ref().and_then(|d| expand(self, d)) {
                        fields.push((k.clone(), j, i, e));
                    }
                }
            }
        }
        for (k, j, i, e) in funcs {
            self.funcs.get_mut(&k).unwrap()[j].1[i].default = Some(e);
        }
        for (k, j, i, e) in methods {
            self.methods.get_mut(&k).unwrap()[j].params[i].default = Some(e);
        }
        for (k, j, i, e) in traits {
            self.trait_methods.get_mut(&k).unwrap()[j].1[i].default = Some(e);
        }
        for (k, j, i, e) in fields {
            self.structs.get_mut(&k).unwrap()[j].1[i].default = Some(e);
        }
        self.raw_defaults.extend(raw.into_inner());
    }

    fn build(items: &[Decl]) -> Self {
        let mut v = Visible {
            structs: HashMap::new(),
            funcs: HashMap::new(),
            variants: HashMap::new(),
            imports: HashMap::new(),
            declared: HashMap::new(),
            members: HashMap::new(),
            methods: HashMap::new(),
            trait_methods: HashMap::new(),
            module_aliases: HashMap::new(),
            module_sources: HashMap::new(),
            pending: Default::default(),
            raw_defaults: Default::default(),
        };
        let traits: std::collections::HashSet<&str> = items
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Trait(t) => Some(t.name.as_str()),
                _ => None,
            })
            .collect();
        for d in items {
            if let DeclKind::Impl(im) = &d.kind {
                // Only a bare name can be a trait declared here; `dep.Base`
                // waits for the merged program.
                let local_trait = match im.trait_or_type.segments.as_slice() {
                    [one] => traits.contains(one.name.as_str()),
                    _ => false,
                };
                if let (true, Some(t)) = (im.from_class, &im.for_type) {
                    if !local_trait {
                        if let Some(c) = t.segments.last() {
                            v.pending.insert(c.name.clone());
                        }
                    }
                }
            }
        }
        for d in items {
            let name = match &d.kind {
                DeclKind::Struct(s) => Some(&s.name),
                DeclKind::Function(f) => Some(&f.name),
                DeclKind::Enum(e) => Some(&e.name),
                _ => None,
            };
            let member = match &d.kind {
                DeclKind::Struct(s) => Some((&s.name, true)),
                DeclKind::Enum(e) => Some((&e.name, true)),
                DeclKind::Let(l) => Some((&l.name, false)),
                DeclKind::Const(c) => Some((&c.name, false)),
                _ => None,
            };
            if let Some((n, is_type)) = member {
                v.members
                    .entry(n.clone())
                    .or_default()
                    .push((d.span.file.clone(), is_type));
            }
            if let Some(n) = name {
                v.declared
                    .entry(d.span.file.clone())
                    .or_default()
                    .insert(n.clone());
            }
            match &d.kind {
                DeclKind::Struct(s) => v
                    .structs
                    .entry(s.name.clone())
                    .or_default()
                    .push((d.span.file.clone(), s.fields.clone())),
                DeclKind::Function(f) if f.params.iter().any(fills_specially) => v
                    .funcs
                    .entry(f.name.clone())
                    .or_default()
                    .push((d.span.file.clone(), f.params.clone())),
                DeclKind::Enum(e) => {
                    let mut named = HashMap::new();
                    for var in &e.variants {
                        let crate::ast::VariantPayload::Tuple(tys) = &var.payload else {
                            continue;
                        };
                        if var.field_names.len() != tys.len() {
                            continue;
                        }
                        let fields = var
                            .field_names
                            .iter()
                            .zip(tys)
                            .map(|(n, t)| StructField {
                                name: n.clone(),
                                ty: t.clone(),
                                default: None,
                                span: var.span.clone(),
                            })
                            .collect();
                        named.insert(var.name.clone(), fields);
                    }
                    if !named.is_empty() {
                        v.variants
                            .entry(e.name.clone())
                            .or_default()
                            .push((d.span.file.clone(), named));
                    }
                }
                DeclKind::Trait(t) => {
                    for f in &t.members {
                        let params = f.params.iter().filter(|p| p.name != "self").cloned();
                        v.trait_methods
                            .entry(f.name.clone())
                            .or_default()
                            .push((t.name.clone(), params.collect()));
                    }
                }
                DeclKind::Impl(im) => {
                    let owner: Option<std::rc::Rc<str>> = impl_class(im).map(Into::into);
                    for f in &im.items {
                        let params: Vec<Param> = f
                            .params
                            .iter()
                            .filter(|p| p.name != "self")
                            .cloned()
                            .collect();
                        v.methods
                            .entry(f.name.clone())
                            .or_default()
                            .push(MethodSig {
                                params,
                                owner: owner.clone(),
                                inherent: im.for_type.is_none(),
                            });
                    }
                }
                DeclKind::Import(im) => {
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
                            v.module_sources
                                .entry(d.span.file.clone())
                                .or_default()
                                .insert(b.clone(), im.source.clone());
                            v.module_aliases
                                .entry(d.span.file.clone())
                                .or_default()
                                .insert(b);
                        }
                    }
                    if im.selectors.is_empty() {
                        continue;
                    }
                    let prefix = import_prefix(&im.source, &d.span.file);
                    let m = v.imports.entry(d.span.file.clone()).or_default();
                    for sel in &im.selectors {
                        let local = sel.alias.clone().unwrap_or_else(|| sel.name.clone());
                        m.insert(local, (sel.name.clone(), prefix.clone()));
                    }
                }
                _ => {}
            }
        }
        v
    }

    /// The parameters to order `args` against for a call to method `name`,
    /// when the call needs it (named arguments, or fewer arguments than
    /// parameters with defaults) and every method of that name has the same
    /// parameter names and defaults.
    fn is_class(&self, name: &str) -> bool {
        let tail = name.rsplit('.').next().unwrap_or(name);
        tail.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && (self.structs.contains_key(name)
                || self
                    .structs
                    .keys()
                    .any(|k| k.rsplit('.').next() == Some(name)))
    }

    fn is_module_alias(&self, name: &str, file: &FileKey) -> bool {
        self.module_aliases
            .get(file)
            .is_some_and(|names| names.contains(name))
    }

    /// The parameters of `f` in `module.f(...)`, when `module` is a
    /// whole-module import alias and `f` has defaults.
    fn module_fn_params(&self, owner: &str, name: &str, file: &FileKey) -> Option<&Vec<Param>> {
        let source = self.module_sources.get(file)?.get(owner)?;
        match source {
            ImportSource::Std(segs) => {
                let key = super::stdlib::mangle_stdlib_fn(segs.first()?, name);
                match self.funcs.get(&key)?.as_slice() {
                    [(_, params)] => Some(params),
                    _ => None,
                }
            }
            ImportSource::Quoted(path) => {
                let mut target = file.parent()?.join(path);
                if target.extension().is_none() {
                    target.set_extension("rv");
                }
                let target = std::fs::canonicalize(&target).ok()?;
                let mut found = self
                    .funcs
                    .iter()
                    .filter(|(k, _)| k.rsplit('.').next() == Some(name))
                    .flat_map(|(_, v)| v.iter())
                    .filter(|(f, _)| std::fs::canonicalize(f.as_path()).is_ok_and(|p| p == target));
                match (found.next(), found.next()) {
                    (Some((_, params)), None) => Some(params),
                    _ => None,
                }
            }
        }
    }

    /// The parameters of method `name` on class `class` (or a class whose
    /// namespaced name ends in `class`).
    fn class_method<'a>(&'a self, class: &str, name: &str) -> Option<&'a Vec<Param>> {
        let sigs = self.methods.get(name)?;
        let own = |s: &&MethodSig| s.owner.as_deref() == Some(class);
        let pick = |mut found: Vec<&'a MethodSig>| {
            found.sort_by_key(|s| !s.inherent);
            match found.as_slice() {
                [only] => Some(&only.params),
                [first, second, ..] if first.inherent && !second.inherent => Some(&first.params),
                _ => None,
            }
        };
        let exact: Vec<&MethodSig> = sigs.iter().filter(own).collect();
        if !exact.is_empty() {
            return pick(exact);
        }
        let tail = class.rsplit('.').next();
        pick(
            sigs.iter()
                .filter(|s| s.owner.as_deref().and_then(|o| o.rsplit('.').next()) == tail)
                .collect(),
        )
    }

    fn method_params(&self, name: &str, args: &[Expr]) -> Option<&Vec<Param>> {
        let sigs = self.methods.get(name)?;
        let first = &sigs.first()?.params;
        let named = args
            .iter()
            .any(|a| matches!(a.kind, ExprKind::NamedArg { .. }));
        let short = args.len() < first.len() && first.iter().any(|p| p.default.is_some());
        let special = first.iter().any(|p| {
            matches!(
                p.kind,
                crate::ast::ParamKind::Rest | crate::ast::ParamKind::Keywords
            )
        });
        if !named && !short && !special {
            return None;
        }
        let traits = self.trait_methods.get(name).into_iter().flatten();
        let same = sigs
            .iter()
            .map(|s| &s.params)
            .chain(traits.map(|(_, p)| p))
            .all(|s| {
                s.len() == first.len()
                    && s.iter().zip(first).all(|(a, b)| {
                        a.name == b.name && a.default == b.default && a.kind == b.kind
                    })
            });
        same.then_some(first)
    }

    fn lookup<'a, T>(
        &self,
        table: &'a HashMap<String, Vec<(FileKey, T)>>,
        name: &str,
        file: &FileKey,
    ) -> Option<&'a T> {
        if let Some(entries) = table.get(name) {
            if name.contains('.') && entries.len() == 1 {
                return Some(&entries[0].1);
            }
            if let Some((_, t)) = entries.iter().find(|(f, _)| f == file) {
                return Some(t);
            }
        }
        let Some((imported, prefix)) = self.imports.get(file).and_then(|m| m.get(name)) else {
            let shadowed = self.declared.get(file).is_some_and(|d| d.contains(name));
            return match table.get(name).map(|v| v.as_slice()) {
                Some([(_, t)]) if !shadowed => Some(t),
                None if !shadowed => self.whole_std_import(table, name, file),
                _ => None,
            };
        };
        let mut found = table
            .iter()
            .filter(|(k, _)| match prefix {
                Some(p) => {
                    k.strip_prefix(p.as_str()) == Some(imported.as_str())
                        || (p.starts_with("std.") && *k == imported)
                }
                None => *k == imported || k.rsplit('.').next() == Some(imported.as_str()),
            })
            .flat_map(|(_, v)| v.iter());
        match (found.next(), found.next()) {
            (Some((_, t)), None) => Some(t),
            _ => None,
        }
    }
}

/// A clashing stdlib type merged as `std.<module>.<name>`, reached by its bare
/// name through exactly one whole-module import of `file`.
impl Visible {
    fn whole_std_import<'a, T>(
        &self,
        table: &'a HashMap<String, Vec<(FileKey, T)>>,
        name: &str,
        file: &FileKey,
    ) -> Option<&'a T> {
        let mut found = self
            .module_sources
            .get(file)?
            .values()
            .filter_map(|src| match src {
                ImportSource::Std(segs) => {
                    let key = super::stdlib::mangle_stdlib_fn(segs.first()?, name);
                    match table.get(&key)?.as_slice() {
                        [(_, t)] => Some(t),
                        _ => None,
                    }
                }
                ImportSource::Quoted(_) => None,
            });
        match (found.next(), found.next()) {
            (Some(t), None) => Some(t),
            _ => None,
        }
    }
}

/// The namespace (with its trailing `.`) a selector import's names are merged
/// under, when it can be worked out here.
fn import_prefix(source: &ImportSource, file: &FileKey) -> Option<String> {
    let key = match source {
        ImportSource::Std(segs) => super::stdlib::mangle_stdlib_fn(segs.first()?, ""),
        ImportSource::Quoted(path) if path.starts_with("./") || path.starts_with("../") => {
            let mut target = file.parent()?.join(path);
            if target.extension().is_none() {
                target.set_extension("rv");
            }
            let canonical = target.canonicalize().ok()?;
            super::stdlib::mangle_local_fn(&super::stdlib::local_module_key(&canonical), "")
        }
        ImportSource::Quoted(_) => return None,
    };
    Some(key)
}

/// Every name a function binds as a value: parameters, `let`/`var`, lambda
/// parameters, and pattern bindings.
/// Names a module-level initializer binds inside itself (lambda parameters,
/// and the locals of block-bodied lambdas), which shadow a class name.
fn init_locals(e: &Expr) -> std::collections::HashSet<String> {
    let func = Function {
        name: String::new(),
        generics: Vec::new(),
        params: Vec::new(),
        ret: None,
        body: crate::ast::FunctionBody::Expr(e.clone()),
        span: e.span.clone(),
    };
    local_names(&func)
}

pub(crate) fn local_names(func: &Function) -> std::collections::HashSet<String> {
    local_bindings(func, false).0
}

/// A local binding: its name, and for a `let`, its annotated class name or
/// the name of the class its initializer calls.
type LocalBinding = (String, Option<String>);

/// The names `func` binds, and with `classes`, each binding with the class
/// it can be read to hold.
fn local_bindings(
    func: &Function,
    classes: bool,
) -> (std::collections::HashSet<String>, Vec<LocalBinding>) {
    let mut out: std::collections::HashSet<String> =
        func.params.iter().map(|p| p.name.clone()).collect();
    let mut copy = func.clone();
    let mut d = Decl {
        span: copy.span.clone(),
        kind: DeclKind::Function(std::mem::replace(
            &mut copy,
            Function {
                name: String::new(),
                generics: Vec::new(),
                params: Vec::new(),
                ret: None,
                body: crate::ast::FunctionBody::None,
                span: func.span.clone(),
            },
        )),
    };
    let names: std::cell::RefCell<Vec<LocalBinding>> = std::cell::RefCell::new(Vec::new());
    let plain = |v: Vec<String>| v.into_iter().map(|n| (n, None));
    visit::walk_decl(
        &mut d,
        &mut |e: &mut Expr| {
            let mut found = Vec::new();
            match &e.kind {
                ExprKind::Lambda { params, .. } => {
                    found.extend(params.iter().map(|p| p.name.clone()));
                }
                ExprKind::For { pattern, .. }
                | ExprKind::IfLet { pattern, .. }
                | ExprKind::WhileLet { pattern, .. } => pattern_names(pattern, &mut found),
                ExprKind::Walrus { name, .. } => found.push(name.clone()),
                ExprKind::Comprehension { clauses, .. } => {
                    for c in clauses {
                        if let crate::ast::CompClause::For { pattern, .. } = c {
                            pattern_names(pattern, &mut found);
                        }
                    }
                }
                ExprKind::Match { arms, .. } => {
                    for a in arms {
                        pattern_names(&a.pattern, &mut found);
                    }
                }
                _ => {}
            }
            names.borrow_mut().extend(plain(found));
        },
        &mut |b: &mut Block| {
            for st in &b.stmts {
                match &st.kind {
                    StmtKind::Let { name, ty, init, .. } => {
                        let class = if classes {
                            ty.as_ref()
                                .and_then(type_class_name)
                                .or_else(|| init.as_ref().and_then(constructed_name))
                        } else {
                            None
                        };
                        names.borrow_mut().push((name.clone(), class));
                    }
                    StmtKind::Fun(f) => names.borrow_mut().push((f.name.clone(), None)),
                    // Forms that later passes turn into the ones above.
                    StmtKind::LetTuple { pattern, .. } | StmtKind::LetElse { pattern, .. } => {
                        let mut found = Vec::new();
                        pattern_names(pattern, &mut found);
                        names.borrow_mut().extend(plain(found));
                    }
                    StmtKind::With { items, .. } => {
                        let found = items.iter().filter_map(|i| i.name.clone()).collect();
                        names.borrow_mut().extend(plain(found));
                    }
                    StmtKind::Try { handlers, .. } => {
                        let mut found = Vec::new();
                        for h in handlers {
                            pattern_names(&h.pattern, &mut found);
                        }
                        names.borrow_mut().extend(plain(found));
                    }
                    _ => {}
                }
            }
        },
    );
    let names = names.into_inner();
    if !classes {
        out.extend(names.into_iter().map(|(n, _)| n));
        return (out, Vec::new());
    }
    out.extend(names.iter().map(|(n, _)| n.clone()));
    (out, names)
}

fn type_class_name(t: &crate::ast::Type) -> Option<String> {
    match &t.kind {
        crate::ast::TypeKind::Path(p) if p.segments.len() == 1 => Some(p.segments[0].name.clone()),
        _ => None,
    }
}

/// The name called in `Name(...)` or built by `Name { ... }`.
fn constructed_name(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Ident { name, .. } => Some(name.clone()),
            _ => None,
        },
        ExprKind::StructLit { name, .. } => Some(name.clone()),
        _ => None,
    }
}

fn pattern_names(p: &crate::ast::Pattern, out: &mut Vec<String>) {
    use crate::ast::PatternKind;
    match &p.kind {
        PatternKind::Ident(n) => out.push(n.clone()),
        PatternKind::Tuple { elements, .. } => {
            for e in elements {
                pattern_names(e, out);
            }
        }
        PatternKind::Or(alts) => {
            if let Some(a) = alts.first() {
                pattern_names(a, out);
            }
        }
        PatternKind::As { pattern, name, .. } => {
            pattern_names(pattern, out);
            out.push(name.clone());
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for e in prefix.iter().chain(rest.as_deref()).chain(suffix.iter()) {
                pattern_names(e, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(sub) => pattern_names(sub, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        _ => {}
    }
}

/// A program's own inherent method replaces a bundled stdlib method of the
/// same name on the same type.
fn drop_shadowed_bundled_methods(items: &mut [Decl]) {
    let bundled = |d: &Decl| d.span.file.to_string_lossy().starts_with("<bundled>");
    let mut own: std::collections::HashSet<(String, String)> = Default::default();
    for d in items.iter() {
        if let DeclKind::Impl(imp) = &d.kind {
            if imp.for_type.is_none() && !bundled(d) {
                let ty = last_name(Some(&imp.trait_or_type.segments));
                for f in &imp.items {
                    own.insert((ty.clone(), f.name.clone()));
                }
            }
        }
    }
    if own.is_empty() {
        return;
    }
    for d in items.iter_mut() {
        if !bundled(d) {
            continue;
        }
        if let DeclKind::Impl(imp) = &mut d.kind {
            if imp.for_type.is_none() {
                let ty = last_name(Some(&imp.trait_or_type.segments));
                imp.items
                    .retain(|f| !own.contains(&(ty.clone(), f.name.clone())));
            }
        }
    }
}

/// Move each method of a class's inherent impl into the impl of the listed
/// trait that declares it.
pub(crate) fn distribute_class_methods(items: &mut [Decl]) {
    let mut trait_methods: HashMap<String, Vec<String>> = HashMap::new();
    for d in items.iter() {
        if let DeclKind::Trait(t) = &d.kind {
            trait_methods.insert(
                t.name.clone(),
                t.members.iter().map(|m| m.name.clone()).collect(),
            );
        }
    }
    let mut owner: HashMap<(String, String), usize> = HashMap::new();
    for (i, d) in items.iter().enumerate() {
        if let DeclKind::Impl(imp) = &d.kind {
            if !imp.from_class || imp.for_type.is_none() {
                continue;
            }
            let class = last_name(imp.for_type.as_ref().map(|p| &p.segments));
            let tr = last_name(Some(&imp.trait_or_type.segments));
            if let Some(names) = trait_methods
                .get(&tr)
                .or_else(|| suffix_get(&trait_methods, &tr))
            {
                for n in names {
                    owner.insert((class.clone(), n.clone()), i);
                }
            }
        }
    }
    if owner.is_empty() {
        return;
    }
    let mut moves: Vec<(usize, Function)> = Vec::new();
    for d in items.iter_mut() {
        if let DeclKind::Impl(imp) = &mut d.kind {
            if !imp.from_class || imp.for_type.is_some() {
                continue;
            }
            let class = last_name(Some(&imp.trait_or_type.segments));
            let mut kept = Vec::new();
            for f in imp.items.drain(..) {
                match owner.get(&(class.clone(), f.name.clone())) {
                    Some(&target) => moves.push((target, f)),
                    None => kept.push(f),
                }
            }
            imp.items = kept;
        }
    }
    for (target, f) in moves {
        if let DeclKind::Impl(imp) = &mut items[target].kind {
            imp.items.push(f);
        }
    }
}

fn last_name(segs: Option<&Vec<crate::ast::TypePathSegment>>) -> String {
    segs.and_then(|s| s.last())
        .map(|s| s.name.clone())
        .unwrap_or_default()
}

fn suffix_get<'a, V>(map: &'a HashMap<String, V>, name: &str) -> Option<&'a V> {
    let mut found = map
        .iter()
        .filter(|(k, _)| k.rsplit('.').next() == Some(name));
    match (found.next(), found.next()) {
        (Some((_, v)), None) => Some(v),
        _ => None,
    }
}

fn fresh(e: &Expr) -> Expr {
    let mut copy = e.clone();
    let subst = HashMap::new();
    let mut tmp = Function {
        name: String::new(),
        generics: Vec::new(),
        params: Vec::new(),
        ret: None,
        body: crate::ast::FunctionBody::Expr(copy.clone()),
        span: e.span.clone(),
    };
    Respan::new(crate::span::next_copy_id(), &subst).function(&mut tmp);
    if let crate::ast::FunctionBody::Expr(x) = tmp.body {
        copy = x;
    }
    copy
}

fn shifted(span: &crate::span::Span) -> crate::span::Span {
    let mut s = span.clone();
    s = s.in_copy(crate::span::next_copy_id());
    s
}

fn bad(msg: String, span: &crate::span::Span) -> RavenError {
    RavenError::resolve(ResolveError::Other(msg), span.clone())
}

fn rewrite(
    e: &mut Expr,
    scope: &Visible,
    file: &FileKey,
    locals: &std::collections::HashSet<String>,
    types: &Receivers,
    strict: bool,
) -> Result<(), RavenError> {
    match &mut e.kind {
        ExprKind::Call { callee, args } => {
            let ExprKind::Ident { name, generics } = &callee.kind else {
                return if strict { check_no_named(args) } else { Ok(()) };
            };
            if locals.contains(name) {
                return if strict { check_no_named(args) } else { Ok(()) };
            }
            let fields = scope.lookup(&scope.structs, name, file).filter(|_| {
                name.rsplit('.')
                    .next()
                    .and_then(|n| n.trim_start_matches('_').chars().next())
                    .is_some_and(|c| c.is_ascii_uppercase())
            });
            if !strict && scope.pending.contains(name.as_str()) {
                return Ok(());
            }
            if let Some(fields) = fields {
                let lit = construct(name.clone(), generics.clone(), args, fields, &e.span)?;
                *e = lit;
                return Ok(());
            }
            if let Some(params) = scope.lookup(&scope.funcs, name, file) {
                let ordered = order_args(name, args, params, &e.span, strict)?;
                *args = ordered;
                return Ok(());
            }
            if let Some((owner, variant)) = name.rsplit_once('.') {
                let fields = scope
                    .lookup(&scope.variants, owner, file)
                    .and_then(|m| m.get(variant));
                if let Some(fields) = fields {
                    let params = variant_params(fields);
                    *args = order_args(name, args, &params, &e.span, strict)?;
                    return Ok(());
                }
            }
            if strict {
                check_no_named(args)
            } else {
                Ok(())
            }
        }
        ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } => {
            // `dep.Class.method()`: name the class directly so the call is an
            // ordinary static method call on it.
            if let ExprKind::Field {
                receiver: inner,
                name: class,
            } = &receiver.kind
            {
                if let ExprKind::Ident { name: owner, .. } = &inner.kind {
                    if !locals.contains(owner) && scope.is_module_alias(owner, file) {
                        let key = qualified_class_fields(scope, class, file)
                            .map(|(k, _)| k.clone())
                            .or_else(|| qualified_member(scope, owner, class, file, true));
                        if let Some(key) = key {
                            receiver.kind = ExprKind::Ident {
                                name: key,
                                generics: Vec::new(),
                            };
                        }
                    }
                }
            }
            if let ExprKind::Ident { name: owner, .. } = &receiver.kind {
                let key = format!("{owner}.{name}");
                if !locals.contains(owner) {
                    let fields = scope
                        .lookup(&scope.variants, owner, file)
                        .and_then(|m| m.get(name.as_str()));
                    if let Some(fields) = fields {
                        let params = variant_params(fields);
                        *args = order_args(&key, args, &params, &e.span, strict)?;
                        return Ok(());
                    }
                    // `dep.Point(x: 1)` through a whole-module alias: the
                    // class keeps its own name, so match on that and pass the
                    // fields in order. The alias rewrite runs later.
                    let qualified = scope
                        .is_module_alias(owner, file)
                        .then(|| qualified_class_fields(scope, name, file))
                        .flatten();
                    if let Some((class, fields)) = qualified {
                        let lit = construct(class.clone(), Vec::new(), args, fields, &e.span)?;
                        *e = lit;
                        return Ok(());
                    }
                    if let Some(params) = scope.module_fn_params(owner, name, file) {
                        *args = order_args(&key, args, params, &e.span, strict)?;
                        return Ok(());
                    }
                }
            }
            if strict {
                // Methods of several classes share this name: when the
                // receiver's class shows in the source, use its method.
                let shared = scope.methods.get(name.as_str()).is_some_and(|sigs| {
                    sigs.len() > 1 && sigs.iter().any(|s| needs_ordering(&s.params, args))
                });
                let keyword_only = scope.methods.get(name.as_str()).is_some_and(|sigs| {
                    sigs.iter().any(|s| {
                        s.params
                            .iter()
                            .any(|p| p.kind == crate::ast::ParamKind::KeywordOnly)
                    })
                });
                if shared || keyword_only {
                    let class = types.class_of(receiver, locals, scope);
                    if let Some(params) = class.and_then(|c| scope.class_method(&c, name)) {
                        if needs_ordering(params, args) {
                            let ordered = order_args(name, args, params, &e.span, strict)?;
                            *args = ordered;
                        }
                        return Ok(());
                    }
                }
                if let Some(params) = scope.method_params(name, args) {
                    let ordered = order_args(name, args, params, &e.span, strict)?;
                    *args = ordered;
                    return Ok(());
                }
                let named = args
                    .iter()
                    .any(|a| matches!(a.kind, ExprKind::NamedArg { .. }));
                let trait_needs = scope
                    .trait_methods
                    .get(name.as_str())
                    .is_some_and(|ts| ts.iter().any(|(_, p)| needs_ordering(p, args)));
                let layouts = if named || shared || trait_needs {
                    per_class_args(scope, name, args, &e.span)?
                } else {
                    None
                };
                // A default that was not expanded with the others is
                // expanded like the call itself; one that cannot be is left
                // out.
                let layouts = layouts
                    .map(|cs| {
                        let none = std::collections::HashSet::new();
                        let plain = Receivers::default();
                        cs.into_iter()
                            .filter_map(|(owner, mut layout)| {
                                let mut ok = true;
                                for x in &mut layout {
                                    if !scope.raw_defaults.contains(&span_key(&x.span)) {
                                        continue;
                                    }
                                    visit::expr(x, &mut |y: &mut Expr| {
                                        if ok
                                            && rewrite(y, scope, file, &none, &plain, strict)
                                                .is_err()
                                        {
                                            ok = false;
                                        }
                                    });
                                }
                                (ok && !layout.iter().any(unusable_default))
                                    .then_some((owner, layout))
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|cs| !cs.is_empty());
                if let Some(choices) = layouts {
                    let ExprKind::MethodCall {
                        receiver,
                        name,
                        generics,
                        args,
                    } = std::mem::replace(&mut e.kind, ExprKind::Bool(false))
                    else {
                        unreachable!("matched a method call above")
                    };
                    let positional = !args
                        .iter()
                        .any(|a| matches!(a.kind, ExprKind::NamedArg { .. }));
                    e.kind = ExprKind::MethodChoice {
                        receiver,
                        name,
                        generics,
                        args,
                        choices,
                        positional,
                    };
                    return Ok(());
                }
                check_no_named(args)
            } else {
                Ok(())
            }
        }
        ExprKind::Field { receiver, name } => {
            // `m.Kind.A` or `m.Class.CONST` through a whole-module alias names
            // the type directly; `m.LIMIT` names the module's global.
            if let ExprKind::Field {
                receiver: inner,
                name: ty,
            } = &receiver.kind
            {
                if let ExprKind::Ident { name: owner, .. } = &inner.kind {
                    if !locals.contains(owner) && scope.is_module_alias(owner, file) {
                        let constant = format!("{ty}.{name}");
                        if let Some(key) = qualified_member(scope, owner, &constant, file, false) {
                            e.kind = ExprKind::Ident {
                                name: key,
                                generics: Vec::new(),
                            };
                        } else if let Some(key) = qualified_member(scope, owner, ty, file, true) {
                            receiver.kind = ExprKind::Ident {
                                name: key,
                                generics: Vec::new(),
                            };
                        }
                    }
                }
            } else if let ExprKind::Ident { name: owner, .. } = &receiver.kind {
                if !locals.contains(owner) && scope.is_module_alias(owner, file) {
                    if let Some(key) = qualified_member(scope, owner, name, file, false) {
                        e.kind = ExprKind::Ident {
                            name: key,
                            generics: Vec::new(),
                        };
                    }
                }
            }
            Ok(())
        }
        ExprKind::StructLit { name, fields, .. } => {
            let Some(decl) = scope.lookup(&scope.structs, name, file) else {
                return Ok(());
            };
            for f in decl {
                if let Some(d) = &f.default {
                    if !fields.iter().any(|x| x.name == f.name) {
                        fields.push(FieldInit {
                            name: f.name.clone(),
                            value: fresh(d),
                            span: e.span.clone(),
                        });
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

type ClassArgs = (String, Vec<Expr>);

fn names_self(e: &Expr) -> bool {
    let mut found = false;
    let mut copy = e.clone();
    visit::expr(&mut copy, &mut |x: &mut Expr| {
        found |= matches!(x.kind, ExprKind::SelfUpper | ExprKind::SelfLower);
    });
    found
}

fn unusable_default(e: &Expr) -> bool {
    let mut found = false;
    let mut copy = e.clone();
    visit::expr(&mut copy, &mut |x: &mut Expr| {
        found |= matches!(
            x.kind,
            ExprKind::SelfUpper | ExprKind::SelfLower | ExprKind::NamedArg { .. }
        );
    });
    found
}

/// For a method call whose classes disagree on the parameters of `name`,
/// the arguments laid out for each class whose method needs them reordered
/// or filled in. The type checker picks the layout of the receiver's class.
/// A call with only positional arguments keeps them as written, under the
/// empty name, for a receiver of any other type.
fn per_class_args(
    scope: &Visible,
    name: &str,
    args: &[Expr],
    span: &crate::span::Span,
) -> Result<Option<Vec<ClassArgs>>, RavenError> {
    let sigs = scope.methods.get(name).map(Vec::as_slice).unwrap_or(&[]);
    let named = args
        .iter()
        .any(|a| matches!(a.kind, ExprKind::NamedArg { .. }));
    let traits = scope
        .trait_methods
        .get(name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    // One layout per class.
    let mut layouts: Vec<(&str, &Vec<Param>, bool)> = Vec::new();
    let mut slot: HashMap<&str, usize> = HashMap::new();
    // A class takes its own method's parameters. Two of its impls
    // (`Box[int]`, `Box[str]`) whose own methods differ give it no layout:
    // the class name alone cannot tell them apart.
    let mut split: std::collections::HashSet<&str> = Default::default();
    let same = |a: &[Param], b: &[Param]| {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| x.name == y.name && x.default == y.default && x.kind == y.kind)
    };
    for s in sigs {
        let Some(o) = s.owner.as_deref() else {
            continue;
        };
        match slot.get(o) {
            Some(&i) if s.inherent && !layouts[i].2 => layouts[i] = (o, &s.params, true),
            Some(&i) if s.inherent && !same(layouts[i].1, &s.params) => {
                split.insert(o);
            }
            Some(_) => {}
            None => {
                slot.insert(o, layouts.len());
                layouts.push((o, &s.params, s.inherent));
            }
        }
    }
    let layouts = layouts
        .into_iter()
        .filter(|(o, _, _)| !split.contains(o))
        .map(|(o, p, _)| (o, p))
        .chain(traits.iter().map(|(t, p)| (t.as_str(), p)));
    let mut choices: Vec<ClassArgs> = Vec::new();
    let mut first_err: Option<RavenError> = None;
    // Layouts name the arguments by index, so each argument is written once
    // however many classes there are.
    let stand_ins: Vec<Expr> = args
        .iter()
        .enumerate()
        .map(|(i, a)| match &a.kind {
            ExprKind::NamedArg { name, value } => Expr {
                kind: ExprKind::NamedArg {
                    name: name.clone(),
                    value: Box::new(Expr::choice_arg(i, value.span.clone())),
                },
                span: a.span.clone(),
            },
            _ => Expr::choice_arg(i, a.span.clone()),
        })
        .collect();
    let mut as_written: Vec<&str> = Vec::new();
    for (owner, params) in layouts {
        if !needs_ordering(params, args) {
            as_written.push(owner);
            continue;
        }
        let mut copy = stand_ins.clone();
        match order_args(name, &mut copy, params, span, true) {
            // A default that names `Self` or `self` only means something in
            // its own class.
            Ok(ordered) if ordered.iter().any(names_self) => {}
            Ok(ordered) => choices.push((owner.to_string(), ordered)),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    // A class whose method takes the arguments as written keeps its own
    // entry, so it is never matched to a same-named class's layout.
    if !choices.is_empty() {
        for owner in as_written {
            choices.push((owner.to_string(), stand_ins.clone()));
        }
    }
    if choices.is_empty() {
        return match first_err {
            Some(e) if named => Err(e),
            _ => Ok(None),
        };
    }
    Ok(Some(choices))
}

/// The merged name of the type (`want_type`) or module global `name` that
/// the module behind alias `owner` declares. A stdlib module is matched by
/// its file and a local one by its canonical path; the name must be
/// declared there exactly once.
fn qualified_member(
    scope: &Visible,
    owner: &str,
    name: &str,
    file: &FileKey,
    want_type: bool,
) -> Option<String> {
    let mut targets: Vec<std::path::PathBuf> = Vec::new();
    match scope.module_sources.get(file).and_then(|m| m.get(owner))? {
        ImportSource::Std(segs) => {
            let m = segs.first()?;
            targets.push(format!("<bundled>/std/{m}.rv").into());
            if let Some(c) = super::stdlib::companion_module(m) {
                targets.push(format!("<bundled>/std/{c}.rv").into());
            }
        }
        ImportSource::Quoted(path) => {
            let mut target = file.parent()?.join(path);
            if target.extension().is_none() {
                target.set_extension("rv");
            }
            targets.push(std::fs::canonicalize(&target).ok()?);
        }
    }
    let from_source = |f: &FileKey| {
        targets.iter().any(|t| f.as_path() == t)
            || std::fs::canonicalize(f.as_path()).is_ok_and(|p| targets.contains(&p))
    };
    let suffix = format!(".{name}");
    let mut found = scope
        .members
        .iter()
        .filter(|(k, _)| *k == name || k.ends_with(&suffix))
        .flat_map(|(k, decls)| decls.iter().map(move |(f, t)| (k, f, *t)))
        .filter(|(_, f, t)| *f != file && *t == want_type && from_source(f));
    match (found.next(), found.next()) {
        (Some((key, _, _)), None) => Some(key.clone()),
        _ => None,
    }
}

/// The fields of class `name` declared in another file, when exactly one
/// such class exists and its name is capitalized like a type.
fn qualified_class_fields<'a>(
    scope: &'a Visible,
    name: &str,
    file: &FileKey,
) -> Option<(&'a String, &'a Vec<StructField>)> {
    if !name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return None;
    }
    // Classes merged from another module are keyed by their namespaced name.
    let mut others = scope
        .structs
        .iter()
        .filter(|(k, _)| k.rsplit('.').next() == Some(name))
        .flat_map(|(k, v)| v.iter().map(move |(f, fields)| (k, f, fields)))
        .filter(|(_, f, _)| *f != file);
    match (others.next(), others.next()) {
        (Some((k, _, fields)), None) => Some((k, fields)),
        _ => None,
    }
}

fn variant_params(fields: &[StructField]) -> Vec<Param> {
    fields
        .iter()
        .map(|f| Param {
            name: f.name.clone(),
            ty: f.ty.clone(),
            default: f.default.clone(),
            kind: Default::default(),
            span: f.span.clone(),
        })
        .collect()
}

/// Whether a call with `args` must be rewritten to match `params`.
fn needs_ordering(params: &[Param], args: &[Expr]) -> bool {
    args.len() != params.len()
        || params
            .iter()
            .any(|p| p.kind != crate::ast::ParamKind::Plain)
        || args
            .iter()
            .any(|a| matches!(a.kind, ExprKind::NamedArg { .. }))
}

/// The class an impl block adds methods to.
fn impl_class(im: &crate::ast::Impl) -> Option<String> {
    let path = im.for_type.as_ref().unwrap_or(&im.trait_or_type);
    path.segments.last().map(|s| s.name.clone())
}

/// The classes of the locals in one function whose class can be read off
/// the source: annotated parameters and `let`s, and `let x = Class(...)`.
/// Named arguments on a method call through one of them match that class's
/// method, even when other classes have a method of the same name.
#[derive(Default)]
struct Receivers {
    bindings: Vec<LocalBinding>,
    /// Built from `bindings` the first time a call needs it.
    locals: std::cell::OnceCell<HashMap<String, Option<String>>>,
    self_class: Option<String>,
}

impl Receivers {
    fn of(func: &Function, mut bindings: Vec<LocalBinding>, self_class: Option<&String>) -> Self {
        let generic = |c: &String| func.generics.iter().any(|g| g.name == *c);
        bindings.extend(func.params.iter().filter(|p| p.name != "self").map(|p| {
            (
                p.name.clone(),
                type_class_name(&p.ty).filter(|c| !generic(c)),
            )
        }));
        Receivers {
            bindings,
            locals: Default::default(),
            self_class: self_class.cloned(),
        }
    }

    /// Each local's class. A name bound to two different classes, or to
    /// something else, has none.
    fn locals(&self, scope: &Visible) -> &HashMap<String, Option<String>> {
        self.locals.get_or_init(|| {
            let mut m: HashMap<String, Option<String>> = HashMap::new();
            for (n, c) in &self.bindings {
                let c = c.clone().filter(|c| scope.is_class(c));
                match m.get(n) {
                    Some(prev) if *prev != c => {
                        m.insert(n.clone(), None);
                    }
                    Some(_) => {}
                    None => {
                        m.insert(n.clone(), c);
                    }
                }
            }
            m
        })
    }

    fn class_of(
        &self,
        e: &Expr,
        locals: &std::collections::HashSet<String>,
        scope: &Visible,
    ) -> Option<String> {
        match &e.kind {
            ExprKind::SelfLower => self.self_class.clone(),
            ExprKind::Paren(x) => self.class_of(x, locals, scope),
            ExprKind::Ident { name, .. } if locals.contains(name) => {
                self.locals(scope).get(name).cloned().flatten()
            }
            ExprKind::Ident { name, .. } if scope.is_class(name) => Some(name.clone()),
            _ => constructed_name(e).filter(|c| scope.is_class(c)),
        }
    }
}

/// One method's parameters and the class it belongs to.
struct MethodSig {
    params: Vec<Param>,
    owner: Option<std::rc::Rc<str>>,
    /// Declared in the class itself rather than in a trait impl, so it wins
    /// over a trait method of the same name.
    inherent: bool,
}

/// Whether a call must be rewritten to fill this parameter.
fn fills_specially(p: &Param) -> bool {
    p.default.is_some() || p.kind != crate::ast::ParamKind::Plain
}

fn check_no_named(args: &[Expr]) -> Result<(), RavenError> {
    for a in args {
        if let ExprKind::NamedArg { name, .. } = &a.kind {
            let msg = if name == ".." {
                "`..base` only works when constructing a class".to_string()
            } else if name == "*" || name == "**" {
                format!("`{name}` only works in a call to a function with a `{name}` parameter")
            } else {
                format!("named argument `{name}` only works on a function or class constructor")
            };
            return Err(bad(msg, &a.span));
        }
    }
    Ok(())
}

/// `Point(1, y: 2, ..base)` as a struct literal.
fn construct(
    name: String,
    generics: Vec<crate::ast::Type>,
    args: &mut Vec<Expr>,
    fields: &[StructField],
    span: &crate::span::Span,
) -> Result<Expr, RavenError> {
    let mut inits: Vec<FieldInit> = Vec::new();
    let mut base: Option<Expr> = None;
    let mut positional = 0usize;
    for a in args.drain(..) {
        match a.into_arg() {
            Arg::Named(n, value, _) if n == ".." => base = Some(value),
            Arg::Named(n, value, at) => {
                if !fields.iter().any(|f| f.name == n) {
                    return Err(bad(format!("`{name}` has no field `{n}`"), &at));
                }
                if inits.iter().any(|i| i.name == n) {
                    return Err(bad(format!("field `{n}` is given twice"), &at));
                }
                inits.push(FieldInit {
                    name: n,
                    value,
                    span: at,
                });
            }
            Arg::Positional(a) => {
                let Some(f) = fields.get(positional) else {
                    return Err(bad(
                        format!(
                            "`{name}` has {} field(s), but more arguments were given",
                            fields.len()
                        ),
                        &a.span,
                    ));
                };
                positional += 1;
                inits.push(FieldInit {
                    name: f.name.clone(),
                    span: a.span.clone(),
                    value: a,
                });
            }
        }
    }
    let base_var = base
        .as_ref()
        .map(|_| format!("__base${}", crate::span::next_copy_id()));
    for f in fields {
        if inits.iter().any(|i| i.name == f.name) {
            continue;
        }
        if let Some(var) = &base_var {
            let use_span = shifted(span);
            let field_span = shifted(span);
            inits.push(FieldInit {
                name: f.name.clone(),
                value: Expr {
                    kind: ExprKind::Field {
                        receiver: Box::new(Expr {
                            kind: ExprKind::Ident {
                                name: var.clone(),
                                generics: Vec::new(),
                            },
                            span: use_span,
                        }),
                        name: f.name.clone(),
                    },
                    span: field_span.clone(),
                },
                span: field_span,
            });
        } else if let Some(d) = &f.default {
            inits.push(FieldInit {
                name: f.name.clone(),
                value: fresh(d),
                span: span.clone(),
            });
        }
    }
    let lit = Expr {
        kind: ExprKind::StructLit {
            name,
            generics,
            fields: inits,
        },
        span: span.clone(),
    };
    let (Some(var), Some(base)) = (base_var, base) else {
        return Ok(lit);
    };
    let let_span = shifted(span);
    let block_span = shifted(span);
    let lit_span = shifted(span);
    let mut lit = lit;
    lit.span = lit_span;
    Ok(Expr {
        kind: ExprKind::Block(Block {
            stmts: vec![Stmt {
                kind: StmtKind::Let {
                    name: var,
                    ty: None,
                    init: Some(base),
                    mutable: false,
                },
                span: let_span,
            }],
            trailing: Some(Box::new(lit)),
            span: block_span.clone(),
        }),
        span: block_span,
    })
}

/// Put named arguments in parameter order and fill defaults.
fn order_args(
    fname: &str,
    args: &mut Vec<Expr>,
    params: &[Param],
    span: &crate::span::Span,
    strict: bool,
) -> Result<Vec<Expr>, RavenError> {
    use crate::ast::ParamKind;
    // Before the whole-program pass runs again over the same call, the
    // arguments that fill non-plain parameters keep their markers, so the
    // second pass sees the call as written.
    let mark = |name: &str, value: Expr| -> Expr {
        if strict {
            return value;
        }
        let span = shifted(&value.span);
        Expr {
            kind: ExprKind::NamedArg {
                name: name.to_string(),
                value: Box::new(value),
            },
            span,
        }
    };
    let rest = params.iter().position(|p| p.kind == ParamKind::Rest);
    let keywords = params.iter().position(|p| p.kind == ParamKind::Keywords);
    let plain: Vec<usize> = params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind == ParamKind::Plain)
        .map(|(i, _)| i)
        .collect();
    let mut slots: Vec<Option<Expr>> = vec![None; params.len()];
    let mut positional = 0usize;
    let mut extra: Vec<Expr> = Vec::new();
    let mut spread: Option<Expr> = None;
    let mut named_extra: Vec<(Expr, Expr)> = Vec::new();
    let mut named_spread: Option<Expr> = None;
    for a in args.drain(..) {
        match a.into_arg() {
            Arg::Named(marker, value, at) if marker == "*" => {
                let Some(r) = rest else {
                    return Err(bad(
                        format!("`{fname}` has no `*` parameter for `*` to fill"),
                        &at,
                    ));
                };
                if spread.is_some() || !extra.is_empty() {
                    return Err(bad(
                        format!(
                            "`*` passes a list as all of `*{}`, so it must come after the other positional arguments and be the only extra one",
                            params[r].name
                        ),
                        &at,
                    ));
                }
                spread = Some(value);
            }
            Arg::Named(marker, value, at) if marker == "**" => {
                let Some(k) = keywords else {
                    return Err(bad(
                        format!("`{fname}` has no `**` parameter for `**` to fill"),
                        &at,
                    ));
                };
                if named_spread.is_some() || !named_extra.is_empty() {
                    return Err(bad(
                        format!(
                            "`**` passes a dict as all of `**{}`, so it must be the only extra named argument",
                            params[k].name
                        ),
                        &at,
                    ));
                }
                named_spread = Some(value);
            }
            Arg::Named(name, value, at) => {
                let found = params.iter().position(|p| {
                    p.name == name && matches!(p.kind, ParamKind::Plain | ParamKind::KeywordOnly)
                });
                if let Some(i) = found {
                    if slots[i].is_some() {
                        return Err(bad(format!("argument `{name}` is given twice"), &at));
                    }
                    slots[i] = Some(value);
                    continue;
                }
                if keywords.is_none() || named_spread.is_some() {
                    return Err(bad(format!("`{fname}` has no parameter `{name}`"), &at));
                }
                if named_extra
                    .iter()
                    .any(|(k, _)| matches!(&k.kind, ExprKind::Str(s) if *s == name))
                {
                    return Err(bad(format!("argument `{name}` is given twice"), &at));
                }
                let key = Expr {
                    kind: ExprKind::Str(name),
                    span: shifted(&at),
                };
                named_extra.push((key, value));
            }
            Arg::Positional(a) => {
                if let Some(&i) = plain.get(positional) {
                    if slots[i].is_some() {
                        return Err(bad(
                            format!(
                                "a positional argument follows a named one in `{fname}`; put positional arguments first"
                            ),
                            &a.span,
                        ));
                    }
                    slots[i] = Some(a);
                    positional += 1;
                } else if rest.is_some() && spread.is_none() {
                    extra.push(a);
                } else {
                    return Err(bad(
                        format!(
                            "`{fname}` takes {} positional argument(s), but more were given",
                            plain.len()
                        ),
                        &a.span,
                    ));
                }
            }
        }
    }
    let mut out = Vec::with_capacity(params.len());
    for (slot, p) in slots.into_iter().zip(params) {
        match p.kind {
            ParamKind::Rest => {
                let v = spread.take().unwrap_or_else(|| Expr {
                    kind: ExprKind::Array(std::mem::take(&mut extra)),
                    span: shifted(span),
                });
                out.push(mark("*", v));
            }
            ParamKind::Keywords => {
                let v = named_spread.take().unwrap_or_else(|| Expr {
                    kind: ExprKind::MapLit(std::mem::take(&mut named_extra)),
                    span: shifted(span),
                });
                out.push(mark("**", v));
            }
            _ => match (slot, &p.default) {
                (Some(v), _) if p.kind == ParamKind::KeywordOnly => out.push(mark(&p.name, v)),
                (Some(v), _) => out.push(v),
                (None, Some(d)) if p.kind == ParamKind::KeywordOnly => {
                    out.push(mark(&p.name, fresh(d)))
                }
                (None, Some(d)) => out.push(fresh(d)),
                (None, None) => {
                    let what = if p.kind == ParamKind::KeywordOnly {
                        "keyword argument"
                    } else {
                        "argument"
                    };
                    return Err(bad(
                        format!("missing {what} `{}` in call to `{fname}`", p.name),
                        span,
                    ));
                }
            },
        }
    }
    Ok(out)
}
