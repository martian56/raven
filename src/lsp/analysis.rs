//! Running the front end on an open document and answering questions about
//! the result.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ast::{Decl, DeclKind, File};
use crate::error::RavenError;
use crate::lexer::Lexer;
use crate::resolve::{
    Binding, FsLoader, ImportTarget, PackageContext, ResolutionMap, ResolvedFile, UseKey,
};
use crate::span::Span;
use crate::tycheck::{Ty, TypeEnv, TypeMap, TypedFile};

const LOW_BITS: usize = (1usize << 40) - 1;

/// One diagnostic as a byte range of the analyzed text.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub start: usize,
    pub end: usize,
    pub warning: bool,
    pub message: String,
}

/// The front end's view of one document.
pub struct Analysis {
    /// The document's URI as the client sent it.
    pub uri: String,
    pub path: Arc<PathBuf>,
    pub text: String,
    pub diagnostics: Vec<Diagnostic>,
    /// The document parsed without desugaring, for the outline.
    pub outline: Option<File>,
    /// The desugared document merged with the modules it imports.
    pub file: Option<File>,
    pub uses: ResolutionMap,
    pub env: Option<TypeEnv>,
    pub types: TypeMap,
}

/// Where a declaration lives.
#[derive(Debug, Clone)]
pub struct Target {
    pub span: Span,
    /// The declared name, to narrow the range to it.
    pub name: Option<String>,
}

/// What a member access resolved to.
pub enum Member {
    Field(String, Ty, Span),
    Method(String, crate::tycheck::FnSig),
    Item(Target),
}

pub fn analyze(text: &str, path: &Path, ctx: Option<&PackageContext>) -> Analysis {
    crate::driver::begin_compilation();
    let path = Arc::new(path.to_path_buf());
    let mut a = Analysis {
        uri: String::new(),
        path: path.clone(),
        text: text.to_string(),
        diagnostics: Vec::new(),
        outline: None,
        file: None,
        uses: ResolutionMap::default(),
        env: None,
        types: TypeMap::default(),
    };
    let (tokens, lex_errors) = Lexer::new(text.to_string(), (*path).clone()).tokenize_recover();
    for e in &lex_errors {
        a.error(e);
    }
    a.outline = Some(crate::parser::parse_syntax_partial(&tokens).0);
    let mut loader = crate::resolve::FsLoader;
    let (macro_table, tokens, mut def_sites) =
        match crate::resolve::expand_file_macros(&tokens, &mut loader) {
            Ok(x) => x,
            Err(e) => {
                a.error(&e);
                return a;
            }
        };
    let (parsed, parse_errors) = crate::parser::parse_with_macros_partial(&tokens, macro_table);
    let clean = parse_errors.is_empty() && lex_errors.is_empty();
    // A syntax error next to a bad token is an echo of it.
    if lex_errors.is_empty() {
        for e in &parse_errors {
            a.error(e);
        }
    }
    let Some((file, interp_sites)) = parsed else {
        return a;
    };
    let (file, module_sites) = match crate::resolve::expand_with_stdlib_ctx(&file, ctx) {
        Ok(x) => x,
        Err(e) => {
            a.error(&e);
            return a;
        }
    };
    def_sites.extend(interp_sites);
    def_sites.extend(module_sites);

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut env = None;
    let mut types = TypeMap::default();
    let mut uses = ResolutionMap::default();
    // The checker assumes a program that resolved; on a file being edited a
    // panic must cost only this analysis, not the server.
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut loader = FsLoader;
        match crate::resolve::resolve_file_partial(&file, &mut loader, ctx, def_sites) {
            Err(es) => errors.extend(es),
            Ok((resolved, resolve_errors)) => {
                errors.extend(resolve_errors);
                match crate::tycheck::check_file_partial(&resolved) {
                    Err(es) => errors.extend(es),
                    Ok((typed, type_errors)) => {
                        errors.extend(type_errors);
                        let TypedFile {
                            env: e,
                            types: t,
                            warnings: w,
                            ..
                        } = typed;
                        env = Some(e);
                        types = t;
                        warnings = w;
                    }
                }
                let ResolvedFile { map, .. } = resolved;
                uses = map;
            }
        }
    }));
    if checked.is_err() {
        crate::driver::begin_compilation();
    }
    // Errors after a syntax error are mostly echoes of it.
    if clean {
        let mut seen = std::collections::HashSet::new();
        for e in &errors {
            if seen.insert((e.span().start, e.span().end, e.plain_message())) {
                a.error(e);
            }
        }
        for w in &warnings {
            a.push(w.span(), true, w.plain_message());
        }
    }
    a.file = Some(file);
    a.uses = uses;
    a.env = env;
    a.types = types;
    a
}

impl Analysis {
    fn error(&mut self, e: &RavenError) {
        self.push(e.span(), false, e.plain_message());
    }

    fn push(&mut self, span: &Span, warning: bool, message: String) {
        let (start, end, message) = match self.local_range(span) {
            Some((s, e)) => (s, e, message),
            None => (0, 0, format!("{}: {}", span, message)),
        };
        self.diagnostics.push(Diagnostic {
            start,
            end,
            warning,
            message,
        });
    }

    /// The byte range `span` covers in this document, if it points into it.
    pub fn local_range(&self, span: &Span) -> Option<(usize, usize)> {
        if let Some((file, offset)) = span.interpolation_origin() {
            return (file == *self.path).then(|| (offset, offset + span.len()));
        }
        if span.file != self.path {
            return None;
        }
        let start = span.start & LOW_BITS;
        let end = (span.end & LOW_BITS).max(start);
        (end <= self.text.len()).then_some((start, end))
    }

    fn key_range(&self, key: &UseKey) -> Option<(usize, usize)> {
        if key.start >> 40 != 0 {
            return None;
        }
        if key.file == self.path {
            return Some((key.start, key.end));
        }
        // A name inside `${...}` is keyed by its place in that piece.
        let span = Span::new(key.file.clone(), key.start, key.end, 1, 1);
        let (file, start) = span.interpolation_origin()?;
        (file == *self.path).then(|| (start, start + span.len()))
    }

    /// The binding of the name under `offset`, with its use range.
    pub fn binding_at(&self, offset: usize) -> Option<((usize, usize), &Binding)> {
        let mut best: Option<((usize, usize), &Binding)> = None;
        for (key, b) in &self.uses.uses {
            let Some((s, e)) = self.key_range(key) else {
                continue;
            };
            if s <= offset
                && offset <= e
                && e > s
                && best.is_none_or(|((bs, be), _)| e - s < be - bs)
            {
                best = Some(((s, e), b));
            }
        }
        best
    }

    /// The type of the innermost expression around `offset`.
    pub fn type_at(&self, offset: usize) -> Option<((usize, usize), &Ty)> {
        let mut best: Option<((usize, usize), &Ty)> = None;
        for (key, t) in &self.types.types {
            let Some((s, e)) = self.key_range(key) else {
                continue;
            };
            if s <= offset
                && offset < e
                && !matches!(t, Ty::Error)
                && best.is_none_or(|((bs, be), _)| e - s < be - bs)
            {
                best = Some(((s, e), t));
            }
        }
        best
    }

    /// The type of the outermost expression that ends at `end`: the receiver
    /// of a `.` written there.
    pub fn type_ending_at(&self, end: usize) -> Option<&Ty> {
        let mut best: Option<(usize, &Ty)> = None;
        for (key, t) in &self.types.types {
            let Some((s, e)) = self.key_range(key) else {
                continue;
            };
            if e == end && !matches!(t, Ty::Error) && best.is_none_or(|(bs, _)| s < bs) {
                best = Some((s, t));
            }
        }
        best.map(|(_, t)| t)
    }

    /// The import a module name ending at `end` stands for (`math` in
    /// `math.sqrt`).
    pub fn module_ending_at(&self, end: usize) -> Option<&crate::resolve::ResolvedImport> {
        for (key, b) in &self.uses.uses {
            if let (Some((_, e)), Binding::ImportAlias(id)) = (self.key_range(key), b) {
                if e == end {
                    return self.uses.imports.get(id.0);
                }
            }
        }
        None
    }

    fn item(&self, id: crate::resolve::DeclId) -> Option<&Decl> {
        self.file.as_ref()?.items.get(id.0)
    }

    /// The declaration a binding names.
    pub fn item_of(&self, b: &Binding) -> Option<&DeclKind> {
        match b {
            Binding::Function(id)
            | Binding::Struct(id)
            | Binding::Enum(id)
            | Binding::Trait(id) => self.item(*id).map(|d| &d.kind),
            Binding::ImportedItem { import_id, name } => {
                let imp = self.uses.imports.get(import_id.0)?;
                let mangled = format!("{}.{name}", imp.mangled_prefix.as_ref()?);
                self.file
                    .as_ref()?
                    .items
                    .iter()
                    .find(|d| decl_name(d) == Some(&mangled))
                    .map(|d| &d.kind)
            }
            _ => None,
        }
    }

    /// Where the declaration a binding names lives.
    pub fn binding_target(&self, b: &Binding) -> Option<Target> {
        let named = |span: &Span, name: &str| Target {
            span: span.clone(),
            name: Some(name.to_string()),
        };
        match b {
            Binding::Function(id)
            | Binding::Struct(id)
            | Binding::Enum(id)
            | Binding::Trait(id)
            | Binding::Const(id)
            | Binding::Static(id) => decl_target(self.item(*id)?),
            Binding::Variant {
                enum_id,
                variant_index,
            } => match &self.item(*enum_id)?.kind {
                DeclKind::Enum(e) => {
                    let v = e.variants.get(*variant_index)?;
                    Some(named(&v.span, &v.name))
                }
                _ => None,
            },
            Binding::Extern {
                decl_id,
                item_index,
            } => match &self.item(*decl_id)?.kind {
                DeclKind::Extern(x) => {
                    let f = x.items.get(*item_index)?;
                    Some(named(&f.span, &f.name))
                }
                _ => None,
            },
            Binding::Param(s) | Binding::Local(s) | Binding::PatternBinding(s) => Some(Target {
                span: s.clone(),
                name: None,
            }),
            Binding::GenericParam { owner, name } => Some(named(owner, name)),
            Binding::ImportAlias(id) => {
                let imp = self.uses.imports.get(id.0)?;
                module_target(imp)
            }
            Binding::ImportedItem { import_id, name } => {
                let imp = self.uses.imports.get(import_id.0)?;
                self.module_member(imp, name)
            }
            Binding::SelfType | Binding::SelfValue => None,
        }
    }

    /// A top-level item of an imported module.
    pub fn module_member(
        &self,
        imp: &crate::resolve::ResolvedImport,
        name: &str,
    ) -> Option<Target> {
        let file = self.file.as_ref()?;
        let mangled = imp.mangled_prefix.as_ref().map(|p| format!("{p}.{name}"));
        let module_file = match &imp.target {
            ImportTarget::StdlibModule { segments } => Some(PathBuf::from(format!(
                "<bundled>/std/{}.rv",
                segments.join("/")
            ))),
            ImportTarget::LocalModule { canonical_path, .. } => Some(canonical_path.clone()),
            ImportTarget::ExternalPackage { .. } => None,
        };
        for d in &file.items {
            if let DeclKind::Extern(x) = &d.kind {
                if module_file.as_ref().is_some_and(|f| *d.span.file == *f) {
                    if let Some(f) = x.items.iter().find(|f| f.name == name) {
                        return Some(Target {
                            span: f.span.clone(),
                            name: Some(name.to_string()),
                        });
                    }
                }
                continue;
            }
            let Some(n) = decl_name(d) else { continue };
            let in_module = module_file.as_ref().is_none_or(|f| *d.span.file == *f);
            if Some(n) == mangled.as_deref() || (n == name && in_module) {
                let mut t = decl_target(d)?;
                t.name = Some(name.to_string());
                return Some(t);
            }
        }
        None
    }

    /// Resolve `name` as a member of `ty`.
    pub fn member(&self, ty: &Ty, name: &str) -> Option<Member> {
        let env = self.env.as_ref()?;
        let ty = ty.strip_self();
        if let Ty::Struct { id, .. } = ty {
            let mut cur = Some(*id);
            let mut steps = 0;
            while let Some(c) = cur {
                let sig = env.structs.get(&c)?;
                if let Some(f) = sig.fields.iter().find(|f| f.name == name) {
                    return Some(Member::Field(f.name.clone(), f.ty.clone(), f.span.clone()));
                }
                cur = sig.base;
                steps += 1;
                if steps > env.structs.len() {
                    break;
                }
            }
        }
        for (m, sig) in methods_of(env, ty) {
            if m == name {
                return Some(Member::Method(m, sig.clone()));
            }
        }
        None
    }

    /// Every field and method of `ty`, for completion: what is called on a
    /// value of it, or on the type itself when `on_type`.
    pub fn members(&self, ty: &Ty, on_type: bool) -> Vec<(String, bool, String)> {
        let mut out: Vec<(String, bool, String)> = Vec::new();
        let ty = ty.strip_self();
        if let Some(env) = &self.env {
            if let Ty::Struct { id, .. } = ty {
                let mut cur = Some(*id);
                let mut steps = 0;
                while let Some(c) = cur {
                    let Some(sig) = env.structs.get(&c) else {
                        break;
                    };
                    for f in sig.fields.iter().filter(|_| !on_type) {
                        if !out.iter().any(|(n, ..)| *n == f.name) {
                            out.push((f.name.clone(), false, f.ty.to_string()));
                        }
                    }
                    cur = sig.base;
                    steps += 1;
                    if steps > env.structs.len() {
                        break;
                    }
                }
            }
            for (m, sig) in methods_of(env, ty) {
                if sig.has_self != on_type && !out.iter().any(|(n, ..)| *n == m) {
                    out.push((m, true, fn_detail(sig)));
                }
            }
        }
        for m in builtin_method_names(ty) {
            if !on_type && !out.iter().any(|(n, ..)| n == m) {
                out.push((m.to_string(), true, String::new()));
            }
        }
        out.retain(|(n, method, _)| {
            !n.starts_with('_') && !(*method && crate::tycheck::is_operator_method(n))
        });
        out
    }

    /// Names visible at `offset` that are not keywords: the document's items
    /// and imports, the prelude, and the locals bound before `offset` in the
    /// enclosing item.
    pub fn names_in_scope(&self, offset: usize) -> Vec<(String, u32)> {
        let mut out: Vec<(String, u32)> = Vec::new();
        let add = |n: &str, kind: u32, out: &mut Vec<(String, u32)>| {
            if !n.is_empty() && !n.contains('.') && !out.iter().any(|(m, _)| m == n) {
                out.push((n.to_string(), kind));
            }
        };
        let Some(file) = &self.file else {
            return out;
        };
        let mut enclosing: Option<(usize, usize)> = None;
        for d in &file.items {
            if let Some((s, e)) = self.local_range(&d.span) {
                if s <= offset && offset <= e {
                    enclosing = Some((s, e));
                }
            }
        }
        if let Some((is, ie)) = enclosing {
            for (key, b) in &self.uses.uses {
                let (
                    Some((s, e)),
                    Binding::Local(d) | Binding::Param(d) | Binding::PatternBinding(d),
                ) = (self.key_range(key), b)
                else {
                    continue;
                };
                let ds = d.start & LOW_BITS;
                if d.file == self.path && ds >= is && ds <= ie && ds < offset {
                    if let Some(n) = self.text.get(s..e) {
                        add(n, 6, &mut out);
                    }
                }
            }
        }
        for d in &file.items {
            let user = d.span.file == self.path;
            let prelude =
                d.span.file.to_str().is_some_and(|f| {
                    f == "<bundled>/std/core.rv" || f == "<bundled>/std/builtins.rv"
                });
            if !user && !prelude {
                continue;
            }
            if let Some(n) = decl_name(d) {
                if !n.starts_with('_') {
                    add(n, decl_kind(d), &mut out);
                }
            }
        }
        for (key, b) in &self.uses.uses {
            if let (Some((s, e)), Binding::ImportAlias(_) | Binding::ImportedItem { .. }) =
                (self.key_range(key), b)
            {
                if let Some(n) = self.text.get(s..e) {
                    add(n, 9, &mut out);
                }
            }
        }
        out
    }
}

/// The methods callable on values of `ty`, by name, from the impls in `env`.
fn methods_of<'e>(env: &'e TypeEnv, ty: &Ty) -> Vec<(String, &'e crate::tycheck::FnSig)> {
    let mut heads = vec![head(ty)];
    if let Ty::Struct { id, .. } = ty {
        let mut cur = env.structs.get(id).and_then(|s| s.base);
        let mut steps = 0;
        while let Some(c) = cur {
            if let Some(s) = env.structs.get(&c) {
                heads.push(Some(s.name.clone()));
                cur = s.base;
            } else {
                break;
            }
            steps += 1;
            if steps > env.structs.len() {
                break;
            }
        }
    }
    let mut out: Vec<(String, &crate::tycheck::FnSig)> = Vec::new();
    for imp in &env.impls {
        if crate::resolve::derive::is_implicit_span(&imp.span) && imp.trait_name.is_none() {
            continue;
        }
        let h = head(imp.self_ty.strip_self());
        if h.is_none() || !heads.contains(&h) {
            continue;
        }
        let mut names: Vec<&String> = imp.methods.keys().collect();
        names.sort();
        for m in names {
            let sig = &imp.methods[m];
            let name = public_method_name(m);
            if !out.iter().any(|(n, _)| *n == name) {
                out.push((name, sig));
            }
        }
    }
    if let Ty::Dyn { name, .. } = ty {
        for t in env.traits.values() {
            if t.name == *name {
                for m in &t.method_order {
                    if let Some(sig) = t.methods.get(m) {
                        if !out.iter().any(|(n, _)| n == m) {
                            out.push((m.clone(), sig));
                        }
                    }
                }
            }
        }
    }
    out
}

/// The name a method is called by: the overload and trait-shadow suffixes
/// stripped.
fn public_method_name(m: &str) -> String {
    let m = m
        .split_once(crate::tycheck::env::TRAIT_METHOD_SEP)
        .map_or(m, |(a, _)| a);
    match crate::tycheck::env::overload_suffix(m) {
        Some((base, _)) => base.to_string(),
        None => m.to_string(),
    }
}

fn head(ty: &Ty) -> Option<String> {
    Some(match ty {
        Ty::Unit => "()".into(),
        Ty::Bool => "bool".into(),
        Ty::Int => "int".into(),
        Ty::Float => "float".into(),
        Ty::Char => "char".into(),
        Ty::Str => "str".into(),
        Ty::Struct { name, .. } | Ty::Enum { name, .. } => name.clone(),
        Ty::Option(_) => "Option".into(),
        Ty::Result(..) => "Result".into(),
        Ty::List(_) => "list".into(),
        Ty::Any => "Any".into(),
        Ty::SelfTy(t) => return head(t),
        _ => return None,
    })
}

fn builtin_method_names(ty: &Ty) -> Vec<&'static str> {
    use crate::tycheck::builtin::*;
    let table = match ty {
        Ty::Option(_) => option_methods(),
        Ty::Result(..) => result_methods(),
        Ty::List(_) => list_methods(),
        Ty::Str => string_methods(),
        Ty::Int => int_methods(),
        Ty::Float => float_methods(),
        _ => Vec::new(),
    };
    table.into_iter().map(|m| m.name).collect()
}

pub fn fn_detail(sig: &crate::tycheck::FnSig) -> String {
    let params: Vec<String> = sig
        .params
        .iter()
        .skip(usize::from(sig.has_self))
        .map(|p| p.to_string())
        .collect();
    let mut s = format!("fun({})", params.join(", "));
    if !matches!(sig.ret, Ty::Unit) {
        s.push_str(&format!(" -> {}", sig.ret));
    }
    s
}

pub fn decl_name(d: &Decl) -> Option<&str> {
    Some(match &d.kind {
        DeclKind::Function(f) => &f.name,
        DeclKind::Struct(s) => &s.name,
        DeclKind::Enum(e) => &e.name,
        DeclKind::Trait(t) => &t.name,
        DeclKind::Const(c) => &c.name,
        DeclKind::Let(l) => &l.name,
        _ => return None,
    })
}

/// The LSP completion item kind of a declaration.
fn decl_kind(d: &Decl) -> u32 {
    match &d.kind {
        DeclKind::Function(_) => 3,
        DeclKind::Struct(_) => 7,
        DeclKind::Enum(_) => 13,
        DeclKind::Trait(_) => 8,
        DeclKind::Const(_) => 21,
        _ => 6,
    }
}

fn decl_target(d: &Decl) -> Option<Target> {
    let name = decl_name(d)?;
    let short = name.rsplit('.').next().unwrap_or(name);
    let span = match &d.kind {
        DeclKind::Struct(s) => s.name_span.clone(),
        _ => d.span.clone(),
    };
    Some(Target {
        span,
        name: Some(short.to_string()),
    })
}

fn module_target(imp: &crate::resolve::ResolvedImport) -> Option<Target> {
    let file = match &imp.target {
        ImportTarget::StdlibModule { segments } => {
            PathBuf::from(format!("<bundled>/std/{}.rv", segments.join("/")))
        }
        ImportTarget::LocalModule { canonical_path, .. } => canonical_path.clone(),
        ImportTarget::ExternalPackage { .. } => return None,
    };
    Some(Target {
        span: Span::new(Arc::new(file), 0, 0, 1, 1),
        name: None,
    })
}
