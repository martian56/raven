//! Import resolution.
//!
//! Three import shapes are recognized:
//!
//! 1. `import std/<path>`: looked up in a static registry of stdlib
//!    module names. Contents are not loaded; member resolution is the
//!    type checker's responsibility.
//! 2. `import "github.com/<user>/<repo>[/<sub>]"`: defers to rvpm. The
//!    resolver records the target and continues.
//! 3. `import "./<path>"` or `"../<path>"`: read through the
//!    [`SourceLoader`] and recursively parsed and resolved.
//!
//! After this pass, every import's alias (or each selector when a
//! selector list is present) is inserted into the current module
//! scope.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::ast::{DeclKind, File, Import, ImportSource};
use crate::error::{RavenError, ResolveError};
use crate::lexer::Lexer;
use crate::parser::parse;
use crate::span::Span;

use super::bindings::{Binding, ImportId, ImportTarget, ResolvedImport};
use super::scope::ScopeStack;

/// Pluggable filesystem hook used for local imports. Tests inject an
/// in memory loader keyed by relative path; the real CLI uses
/// [`FsLoader`].
pub trait SourceLoader {
    /// Resolve `target` (a relative path like `./helpers` or
    /// `../util`) starting from `importing` (the path of the file
    /// containing the import). Return `Some((canonical_path, source))`
    /// when found, `None` otherwise.
    fn load(&mut self, importing: &Path, target: &str) -> Option<LoadedSource>;
}

/// One loaded source file's text plus a canonical path used for cycle
/// detection.
#[derive(Debug, Clone)]
pub struct LoadedSource {
    pub canonical_path: PathBuf,
    pub source: String,
}

/// Filesystem backed loader. Resolves `target` relative to
/// `importing.parent()` and reads the file from disk. A `.rv`
/// extension is appended if `target` does not already have an
/// extension. Used by the CLI; tests rarely touch this.
#[derive(Debug, Default)]
pub struct FsLoader;

impl SourceLoader for FsLoader {
    fn load(&mut self, importing: &Path, target: &str) -> Option<LoadedSource> {
        let parent = importing.parent().unwrap_or_else(|| Path::new("."));
        let mut path = parent.join(target);
        if path.extension().is_none() {
            path.set_extension("rv");
        }
        let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());
        let source = std::fs::read_to_string(&path).ok()?;
        Some(LoadedSource {
            canonical_path,
            source,
        })
    }
}

/// Wraps a loader and remembers each `(importing dir, target)` lookup, so a
/// module reached by many import edges is read from disk once per compile.
pub struct CachingLoader<'a> {
    inner: &'a mut dyn SourceLoader,
    cache: HashMap<PathBuf, Option<LoadedSource>>,
}

impl<'a> CachingLoader<'a> {
    pub fn new(inner: &'a mut dyn SourceLoader) -> Self {
        CachingLoader {
            inner,
            cache: HashMap::new(),
        }
    }
}

impl SourceLoader for CachingLoader<'_> {
    fn load(&mut self, importing: &Path, target: &str) -> Option<LoadedSource> {
        let parent = importing.parent().unwrap_or_else(|| Path::new("."));
        let key = parent.join(target);
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let loaded = self.inner.load(importing, target);
        self.cache.insert(key, loaded.clone());
        loaded
    }
}

/// The recognized stdlib module names. Anything else under `std.` is
/// `UnresolvedImport`.
pub const STDLIB_MODULES: &[&str] = &[
    "builtins",
    "io",
    "iter",
    "itertools",
    "functools",
    "list",
    "option",
    "collections",
    "cmp",
    "hash",
    "encoding",
    "crypto",
    "log",
    "compress",
    "bytes",
    "url",
    "uuid",
    "signal",
    "random",
    "fmt",
    "string",
    "math",
    "path",
    "error",
    "env",
    "test",
    "fs",
    "net",
    "http",
    "time",
    "json",
    "regex",
    "process",
    "ffi",
    "sync",
    "tls",
    "csv",
    "toml",
    "ini",
    "textwrap",
    "html",
    "xml",
    "mail",
    "mimetypes",
    "archive",
    "heapq",
    "bisect",
    "cli",
    "glob",
    "shutil",
    "shlex",
    "difflib",
    "calendar",
    "pprint",
    "template",
    "tempfile",
    "secrets",
    "websocket",
    "statistics",
    "bigint",
    "decimal",
    "fractions",
    "unicodedata",
];

/// Resolve every import declaration in `file`, inserting alias /
/// selector bindings into `scope` and appending [`ResolvedImport`]s to
/// `out_imports`.
///
/// `in_progress` carries the set of canonical paths currently being
/// resolved so we can detect a cycle. The set is mutated as files are
/// pushed and popped during recursion.
pub fn resolve_imports(
    file: &File,
    scope: &mut ScopeStack,
    loader: &mut dyn SourceLoader,
    out_imports: &mut Vec<ResolvedImport>,
    in_progress: &mut HashSet<PathBuf>,
) -> Result<(), RavenError> {
    resolve_imports_ctx(file, scope, loader, out_imports, in_progress, None)
}

/// Resolve every import like [`resolve_imports`], binding external import
/// selectors against `ctx` (the rvpm cache plus the project lock) so they
/// resolve to the `ext.`-namespaced symbols the expander merged. When
/// `ctx` is `None`, external imports stay deferred.
pub fn resolve_imports_ctx(
    file: &File,
    scope: &mut ScopeStack,
    loader: &mut dyn SourceLoader,
    out_imports: &mut Vec<ResolvedImport>,
    in_progress: &mut HashSet<PathBuf>,
    ctx: Option<&super::stdlib::PackageContext>,
) -> Result<(), RavenError> {
    let mut walk = ImportWalk {
        in_progress,
        done: HashMap::new(),
    };
    resolve_imports_walk(file, scope, loader, out_imports, &mut walk, ctx)
}

/// Cycle and memo state for one import walk. `in_progress` is the DFS stack
/// used for cycle detection; `done` holds the exported names of every module
/// whose imports already resolved, so a module shared by many importers is
/// parsed and walked once.
struct ImportWalk<'a> {
    in_progress: &'a mut HashSet<PathBuf>,
    done: HashMap<PathBuf, Vec<String>>,
}

fn resolve_imports_walk(
    file: &File,
    scope: &mut ScopeStack,
    loader: &mut dyn SourceLoader,
    out_imports: &mut Vec<ResolvedImport>,
    walk: &mut ImportWalk<'_>,
    ctx: Option<&super::stdlib::PackageContext>,
) -> Result<(), RavenError> {
    for decl in &file.items {
        let DeclKind::Import(import) = &decl.kind else {
            continue;
        };
        let id = ImportId(out_imports.len());
        let mut resolved = resolve_one_import(import, &decl.span, loader, walk, id)?;
        resolved.mangled_prefix = import_mangle_prefix(&resolved.target, ctx);
        if let ImportTarget::StdlibModule { segments } = &resolved.target {
            if let Some(m) = segments.first() {
                resolved.externs = super::stdlib::module_extern_names(m);
            }
        }
        bind_import(import, &resolved, id, scope, ctx)?;
        out_imports.push(resolved);
    }
    bind_namespaced_std_types(file, scope)?;
    Ok(())
}

/// A stdlib type whose name another merged module also declares is merged as
/// `std.<module>.<name>`. A whole-module import (`import std.csv`) still
/// brings it in under its bare name, unless two imported modules declare it.
fn bind_namespaced_std_types(file: &File, scope: &mut ScopeStack) -> Result<(), RavenError> {
    let clash = super::stdlib::clashing_types();
    if clash.is_empty() {
        return Ok(());
    }
    let mut found: HashMap<String, Vec<(Binding, Span)>> = HashMap::new();
    for decl in &file.items {
        let DeclKind::Import(import) = &decl.kind else {
            continue;
        };
        let ImportSource::Std(segments) = &import.source else {
            continue;
        };
        let Some(module) = segments.first() else {
            continue;
        };
        if !import.selectors.is_empty() {
            continue;
        }
        let declared = super::stdlib::module_type_names(module);
        for name in clash.iter().filter(|n| declared.contains(*n)) {
            let mangled = super::stdlib::mangle_stdlib_fn(module, name);
            if let Some(entry) = scope.lookup(&mangled) {
                found
                    .entry(name.clone())
                    .or_default()
                    .push((entry.binding.clone(), import.span.clone()));
            }
        }
    }
    let mut names: Vec<_> = found.into_iter().collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, mut hits) in names {
        if hits.len() == 1 && scope.lookup(&name).is_none() {
            let (binding, span) = hits.pop().expect("one hit");
            scope.insert(&name, binding, span)?;
        }
    }
    Ok(())
}

/// The namespacing prefix the expander merges this import's source functions
/// under, so a module-alias call `alias.fn()` can resolve to `<prefix>.fn`.
/// Mirrors the keys [`bind_import`] uses for selectors.
fn import_mangle_prefix(
    target: &ImportTarget,
    ctx: Option<&super::stdlib::PackageContext>,
) -> Option<String> {
    use super::stdlib;
    match target {
        ImportTarget::StdlibModule { segments } => segments.first().map(|m| {
            stdlib::mangle_stdlib_fn(m, "")
                .trim_end_matches(stdlib::NAMESPACE_SEP)
                .to_string()
        }),
        ImportTarget::LocalModule { canonical_path, .. } => {
            Some(stdlib::local_module_key(canonical_path))
        }
        ImportTarget::ExternalPackage {
            host,
            user,
            repo,
            subpath,
        } => {
            let source = format!("github.com/{}/{}", user, repo);
            ctx.and_then(|c| c.external_source_path(&source, subpath))
                .map(|src| stdlib::external_module_key(host, user, repo, &src))
        }
    }
}

fn resolve_one_import(
    import: &Import,
    decl_span: &Span,
    loader: &mut dyn SourceLoader,
    walk: &mut ImportWalk<'_>,
    id: ImportId,
) -> Result<ResolvedImport, RavenError> {
    match &import.source {
        ImportSource::Std(segments) => {
            // The first segment after `std` is the module name; nested
            // segments select a submodule, which is also looked up in
            // the registry by its leading name.
            let head = segments
                .first()
                .ok_or_else(|| invalid_import(decl_span, "std import has no module name"))?;
            if !STDLIB_MODULES.contains(&head.as_str()) {
                let err = RavenError::resolve(
                    ResolveError::UnresolvedImport(format!("std.{}", segments.join("."))),
                    import.span.clone(),
                );
                return Err(match crate::error::closest_match(head, STDLIB_MODULES.iter().copied()) {
                    Some(m) => err.with_hint(format!("did you mean `std.{m}`?")),
                    None => err.with_hint("unknown stdlib module; the standard library modules are listed at https://martian56.github.io/raven/guide/standard-library/"),
                });
            }
            Ok(ResolvedImport {
                id,
                path: format!("std/{}", segments.join("/")),
                target: ImportTarget::StdlibModule {
                    segments: segments.clone(),
                },
                mangled_prefix: None,
                externs: Vec::new(),
                span: import.span.clone(),
            })
        }
        ImportSource::Quoted(path) => {
            if let Some(pkg) = parse_github_path(path) {
                Ok(ResolvedImport {
                    id,
                    path: path.clone(),
                    target: pkg,
                    mangled_prefix: None,
                    externs: Vec::new(),
                    span: import.span.clone(),
                })
            } else if path.starts_with("./") || path.starts_with("../") {
                resolve_local_import(import, decl_span, path, loader, walk, id)
            } else {
                Err(RavenError::resolve(
                    ResolveError::UnresolvedImport(path.clone()),
                    import.span.clone(),
                )
                .with_hint("expected `std/...`, `github.com/<user>/<repo>`, or `./relative` path"))
            }
        }
    }
}

thread_local! {
    static STRICT_PACKAGES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make a package import without a package context an error. The `raven`
/// commands turn it on; editor analysis leaves it off so a file with an
/// unresolved import still gets its other names.
pub fn reject_package_imports(on: bool) {
    STRICT_PACKAGES.with(|s| s.set(on));
}

/// The error for the first `github.com/...` import in `file` when nothing
/// reads `rv.toml` (a plain `raven run`, `build` or `check`), pointing at
/// rvpm and at the manifest above the file when there is one.
pub fn unresolvable_package_import(file: &crate::ast::File) -> Option<RavenError> {
    if !STRICT_PACKAGES.with(|s| s.get()) {
        return None;
    }
    file.items.iter().find_map(|d| {
        let DeclKind::Import(i) = &d.kind else {
            return None;
        };
        let ImportSource::Quoted(path) = &i.source else {
            return None;
        };
        GithubPath::parse(path)?;
        let manifest = std::path::absolute(i.span.file.as_path())
            .ok()
            .and_then(|p| {
                p.ancestors()
                    .skip(1)
                    .map(|d| d.join("rv.toml"))
                    .find(|m| m.is_file())
            });
        let hint = match manifest {
            Some(m) => format!(
                "this file belongs to the package in `{}`; use `rvpm run` or `rvpm build` there, which install its dependencies",
                m.display()
            ),
            None => "`raven` compiles one file and does not install packages; make a package with `rvpm new`, add the dependency with `rvpm add`, then use `rvpm run` or `rvpm build`".to_string(),
        };
        Some(
            RavenError::resolve(
                ResolveError::Other(format!(
                    "cannot import `{path}`: `raven run`, `raven build` and `raven check` do not read rv.toml"
                )),
                i.span.clone(),
            )
            .with_hint(hint),
        )
    })
}

fn parse_github_path(s: &str) -> Option<ImportTarget> {
    let parts = GithubPath::parse(s)?;
    Some(ImportTarget::ExternalPackage {
        host: parts.host,
        user: parts.user,
        repo: parts.repo,
        subpath: parts.subpath,
    })
}

/// The components of a `github.com/<user>/<repo>[/<sub>...]` import or
/// dependency path. Shared by the resolver and the rvpm manifest parser
/// so both agree on what a valid package identity looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubPath {
    pub host: String,
    pub user: String,
    pub repo: String,
    pub subpath: Vec<String>,
}

impl GithubPath {
    /// Parse a `github.com/<user>/<repo>[/<sub>...]` string. Returns
    /// `None` when the prefix is missing or `user`/`repo` are empty.
    pub fn parse(s: &str) -> Option<GithubPath> {
        let rest = s.strip_prefix("github.com/")?;
        let mut parts = rest.split('/');
        let user = parts.next()?.to_string();
        let repo = parts.next()?.to_string();
        let subpath: Vec<String> = parts.map(|s| s.to_string()).collect();
        // Every segment becomes a directory name under the cache, so each must
        // be a single, in-tree path component that cannot escape the cache
        // root. The user and repo also reach URLs and git, so they are held to
        // the characters GitHub allows.
        if !crate::pkg::is_valid_repo_name(&user)
            || !crate::pkg::is_valid_repo_name(&repo)
            || !subpath
                .iter()
                .all(|s| crate::pkg::is_safe_cache_component(s))
        {
            return None;
        }
        Some(GithubPath {
            host: "github.com".to_string(),
            user,
            repo,
            subpath,
        })
    }
}

fn resolve_local_import(
    import: &Import,
    _decl_span: &Span,
    path: &str,
    loader: &mut dyn SourceLoader,
    walk: &mut ImportWalk<'_>,
    id: ImportId,
) -> Result<ResolvedImport, RavenError> {
    let importing_file = (*import.span.file).clone();
    let loaded = loader.load(&importing_file, path).ok_or_else(|| {
        RavenError::resolve(
            ResolveError::UnresolvedImport(path.to_string()),
            import.span.clone(),
        )
        .with_hint("file not found by the source loader")
    })?;

    if walk.in_progress.contains(&loaded.canonical_path) {
        return Err(RavenError::resolve(
            ResolveError::CyclicImport(path.to_string()),
            import.span.clone(),
        ));
    }
    if let Some(names) = walk.done.get(&loaded.canonical_path) {
        let names = names.clone();
        return Ok(local_module_import(
            import,
            path,
            id,
            loaded.canonical_path,
            names,
        ));
    }

    // Lex, parse, and walk the inner file to discover what names it
    // exports. We don't resolve the inner file's bodies here (use sites
    // inside the inner file are not our concern at this pass); we only
    // need its top level names to populate `module_names`. The parse is
    // shared with the expander, which parsed the same file for its renames.
    let inner_file =
        match super::stdlib::parsed_local_module(&loaded.source, &loaded.canonical_path) {
            Some(file) => file,
            None => {
                let tokens = Lexer::new(loaded.source.clone(), loaded.canonical_path.clone())
                    .tokenize()
                    .map_err(|e| {
                        // Surface the underlying lex error with the import span so
                        // the user sees where the import points at.
                        RavenError::resolve(
                            ResolveError::UnresolvedImport(path.to_string()),
                            import.span.clone(),
                        )
                        .with_hint(format!("inner file failed to lex: {}", e))
                    })?;
                let file = parse(&tokens).map_err(|e| {
                    RavenError::resolve(
                        ResolveError::UnresolvedImport(path.to_string()),
                        import.span.clone(),
                    )
                    .with_hint(format!("inner file failed to parse: {}", e))
                })?;
                std::rc::Rc::new(file)
            }
        };

    walk.in_progress.insert(loaded.canonical_path.clone());

    // Recursively resolve the inner file's imports too. We don't
    // care about its bindings (it has its own scope), but a transitive
    // cyclic import should surface during this recursion.
    let mut inner_scope = ScopeStack::new();
    let mut inner_imports = Vec::new();
    let inner_result = resolve_imports_walk(
        &inner_file,
        &mut inner_scope,
        loader,
        &mut inner_imports,
        walk,
        None,
    );
    walk.in_progress.remove(&loaded.canonical_path);
    inner_result?;

    // Collect inner top level names so callers can ask the module what
    // it exports. We avoid running the full item collection so a single
    // duplicate inside the imported file doesn't fail the importing
    // file's resolution; that's the inner file's problem when it gets
    // resolved on its own.
    let mut module_names: Vec<String> = Vec::new();
    for d in &inner_file.items {
        match &d.kind {
            DeclKind::Function(f) => module_names.push(f.name.clone()),
            DeclKind::Struct(s) => module_names.push(s.name.clone()),
            DeclKind::Trait(t) => module_names.push(t.name.clone()),
            DeclKind::Enum(e) => module_names.push(e.name.clone()),
            DeclKind::Const(c) => module_names.push(c.name.clone()),
            DeclKind::Let(l) => module_names.push(l.name.clone()),
            DeclKind::Extern(ext) => {
                for it in &ext.items {
                    module_names.push(it.name.clone());
                }
            }
            // A macro exports no importable module name, and only appears in
            // formatter-parsed source anyway.
            DeclKind::Impl(_)
            | DeclKind::Import(_)
            | DeclKind::Macro(_)
            | DeclKind::MacroCall(_)
            | DeclKind::Stmt(_) => {}
        }
    }

    walk.done
        .insert(loaded.canonical_path.clone(), module_names.clone());
    Ok(local_module_import(
        import,
        path,
        id,
        loaded.canonical_path,
        module_names,
    ))
}

fn local_module_import(
    import: &Import,
    path: &str,
    id: ImportId,
    canonical_path: PathBuf,
    module_names: Vec<String>,
) -> ResolvedImport {
    ResolvedImport {
        id,
        path: path.to_string(),
        target: ImportTarget::LocalModule {
            canonical_path,
            module_names,
        },
        mangled_prefix: None,
        externs: Vec::new(),
        span: import.span.clone(),
    }
}

/// A function that namespaces a bare selector name to the symbol the
/// expander merged it under (`std.<module>.<name>` or `loc.<hash>.<name>`).
type Mangle = Box<dyn Fn(&str) -> String>;

/// Insert the alias and any selector names into `scope`.
fn bind_import(
    import: &Import,
    resolved: &ResolvedImport,
    id: ImportId,
    scope: &mut ScopeStack,
    ctx: Option<&super::stdlib::PackageContext>,
) -> Result<(), RavenError> {
    // The namespaced prefix a selective import resolves against, used to
    // find the functions the expander merged ahead of this pass. A bundled
    // `std/<module>` import maps to `std.<module>.<name>`; a local
    // `./<file>` import maps to `loc.<hash>.<name>` keyed by the loaded
    // module's canonical path. When the namespaced function is present, the
    // selector binds directly to it so the rest of the pipeline sees the
    // bare name as an ordinary call to a known function rather than a
    // deferred import member. The same namespacing key is computed by the
    // expander when it merges the module, so the two always agree.
    let mangle: Option<Mangle> = match &resolved.target {
        ImportTarget::StdlibModule { segments } => segments.first().map(|m| {
            let module = m.clone();
            Box::new(move |name: &str| super::stdlib::mangle_stdlib_fn(&module, name)) as Mangle
        }),
        ImportTarget::LocalModule { canonical_path, .. } => {
            let key = super::stdlib::local_module_key(canonical_path);
            Some(Box::new(move |name: &str| {
                super::stdlib::mangle_local_fn(&key, name)
            }))
        }
        ImportTarget::ExternalPackage {
            host,
            user,
            repo,
            subpath,
        } => {
            // Bind external selectors to the `ext.`-namespaced symbols the
            // expander merged from the cache, computed from the resolved
            // source path. Without a package context the import stays
            // deferred (no mangle).
            let source = format!("github.com/{}/{}", user, repo);
            match ctx.and_then(|c| c.external_source_path(&source, subpath)) {
                Some(src_path) => {
                    let key = super::stdlib::external_module_key(host, user, repo, &src_path);
                    Some(Box::new(move |name: &str| {
                        super::stdlib::mangle_external_fn(&key, name)
                    }))
                }
                None => None,
            }
        }
    };

    if !import.selectors.is_empty() {
        for sel in &import.selectors {
            // `name` is the exported name; `local` is what it binds as (the
            // rename from `name as local`, otherwise `name` itself).
            let name = &sel.name;
            let local = sel.local();
            // Bind the selector to the namespaced function the expander
            // merged into the module scope. Fall back to the deferred
            // `ImportedItem` binding when the function is not present (an
            // unknown selector, a TYPE name which keeps its own un
            // namespaced name, or a resolver run that did not merge the
            // module, as in unit tests that call `resolve_imports`
            // directly).
            if let Some(mangle) = &mangle {
                let mangled = mangle(name);
                if let Some(entry) = scope.lookup(&mangled) {
                    let binding = entry.binding.clone();
                    scope.insert(local, binding, import.span.clone())?;
                    continue;
                }
                // A type (struct, enum, trait) merged from the module keeps
                // its own name, and a bundled module may export an
                // `extern "C"` function under its bare C name. The merged
                // declaration is already in scope under its exported name, so
                // without a rename the selector needs no new binding; with a
                // rename, bind the local name to that same declaration.
                if let Some(entry) = scope.lookup(name) {
                    if matches!(
                        entry.binding,
                        Binding::Extern { .. }
                            | Binding::Struct(_)
                            | Binding::Enum(_)
                            | Binding::Trait(_)
                    ) {
                        if local != name.as_str() {
                            let binding = entry.binding.clone();
                            scope.insert(local, binding, import.span.clone())?;
                        }
                        continue;
                    }
                }
            }
            if let ImportTarget::StdlibModule { segments } = &resolved.target {
                if let Some(err) = unknown_std_selector(segments, name, &import.span) {
                    return Err(err);
                }
            }
            scope.insert(
                local,
                Binding::ImportedItem {
                    import_id: id,
                    name: name.clone(),
                },
                import.span.clone(),
            )?;
        }
    } else {
        let alias = match (&import.alias, &resolved.target) {
            (Some(a), _) => a.clone(),
            (None, ImportTarget::StdlibModule { segments }) => segments
                .last()
                .cloned()
                .unwrap_or_else(|| "std".to_string()),
            (None, ImportTarget::ExternalPackage { repo, subpath, .. }) => {
                subpath.last().cloned().unwrap_or_else(|| repo.clone())
            }
            (None, ImportTarget::LocalModule { canonical_path, .. }) => canonical_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "module".to_string()),
        };
        scope.insert(&alias, Binding::ImportAlias(id), import.span.clone())?;
    }
    Ok(())
}

/// The error for `from std.<module> import name` when the bundled module
/// declares no `name`.
fn unknown_std_selector(segments: &[String], name: &str, span: &Span) -> Option<RavenError> {
    let module = segments.first()?;
    let exports = super::stdlib::module_exports(module)?;
    if exports.contains(name) {
        return None;
    }
    let err = RavenError::resolve(
        ResolveError::Other(format!(
            "module `std.{}` has no `{}`",
            segments.join("."),
            name
        )),
        span.clone(),
    );
    let near =
        crate::error::closest_match(name, exports.iter().map(|s| s.as_str())).or_else(|| {
            exports
                .iter()
                .filter(|e| name.starts_with(&format!("{e}_")))
                .max_by_key(|e| e.len())
                .map(|s| s.as_str())
        });
    Some(match near {
        Some(m) => err.with_hint(format!("did you mean `{m}`?")),
        None => err,
    })
}

/// The names a module declares at the top level, which another file can import.
pub(super) fn declared_names(file: &File) -> HashSet<&str> {
    let mut names = HashSet::new();
    for d in &file.items {
        match &d.kind {
            DeclKind::Function(f) => {
                names.insert(f.name.as_str());
            }
            DeclKind::Struct(s) => {
                names.insert(s.name.as_str());
            }
            DeclKind::Trait(t) => {
                names.insert(t.name.as_str());
            }
            DeclKind::Enum(e) => {
                names.insert(e.name.as_str());
            }
            DeclKind::Const(c) => {
                names.insert(c.name.as_str());
            }
            DeclKind::Let(l) => {
                names.insert(l.name.as_str());
            }
            DeclKind::Extern(ext) => names.extend(ext.items.iter().map(|it| it.name.as_str())),
            _ => {}
        }
    }
    names
}

/// Check each selector of `import` against `module`, the file it names.
pub(super) fn check_selectors(
    import: &Import,
    path: &str,
    module: &File,
    names: &HashSet<&str>,
    is_macro: &dyn Fn(&str) -> bool,
) -> Result<(), RavenError> {
    for sel in &import.selectors {
        if !names.contains(sel.name.as_str()) && !is_macro(&sel.name) {
            return Err(unknown_module_selector(
                path,
                module,
                names,
                &sel.name,
                &import.span,
            ));
        }
    }
    Ok(())
}

/// The error for `from "./lib" import name` when `lib` does not declare
/// `name`.
fn unknown_module_selector(
    path: &str,
    module: &File,
    names: &HashSet<&str>,
    name: &str,
    span: &Span,
) -> RavenError {
    let err = RavenError::resolve(
        ResolveError::Other(format!("module `{path}` has no `{name}`")),
        span.clone(),
    );
    let reexported = module.items.iter().find_map(|d| match &d.kind {
        DeclKind::Import(i) if i.selectors.iter().any(|s| s.local() == name) => {
            Some(match &i.source {
                ImportSource::Quoted(p) => p.clone(),
                ImportSource::Std(segs) => format!("std.{}", segs.join(".")),
            })
        }
        _ => None,
    });
    if let Some(from) = reexported {
        return err.with_hint(format!(
            "`{path}` only imports `{name}` (from `{from}`); import it from the module that declares it"
        ));
    }
    let builtin = super::stdlib::module_exports("core").is_some_and(|e| e.contains(name))
        || ["error", "string", "collections"]
            .iter()
            .any(|m| super::stdlib::module_type_names(m).contains(name));
    if builtin {
        return err.with_hint(format!(
            "`{name}` is built in and always in scope; remove it from this import"
        ));
    }
    match crate::error::closest_match(name, names.iter().copied()) {
        Some(m) => err.with_hint(format!("did you mean `{m}`?")),
        None => err,
    }
}

fn invalid_import(span: &Span, msg: &str) -> RavenError {
    RavenError::resolve(
        ResolveError::UnresolvedImport(msg.to_string()),
        span.clone(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use crate::lexer::Lexer;
    use crate::parser::parse;

    use super::super::scope::ScopeStack;

    #[test]
    fn github_path_rejects_traversal_segments() {
        use super::GithubPath;
        assert!(GithubPath::parse("github.com/user/repo").is_some());
        assert!(GithubPath::parse("github.com/../etc/passwd").is_none());
        assert!(GithubPath::parse("github.com/user/repo/../..").is_none());
        assert!(GithubPath::parse("github.com/user/..").is_none());
    }
    use super::*;

    /// In memory loader keyed by relative target path (already
    /// normalized by the caller's parent directory in the test).
    #[derive(Default)]
    struct MapLoader {
        files: HashMap<String, (PathBuf, String)>,
    }

    impl MapLoader {
        fn add(&mut self, key: &str, canon: &str, src: &str) {
            self.files
                .insert(key.to_string(), (PathBuf::from(canon), src.to_string()));
        }
    }

    impl SourceLoader for MapLoader {
        fn load(&mut self, _importing: &Path, target: &str) -> Option<LoadedSource> {
            let (canon, src) = self.files.get(target)?;
            Some(LoadedSource {
                canonical_path: canon.clone(),
                source: src.clone(),
            })
        }
    }

    fn parse_src(src: &str, path: &str) -> File {
        let tokens = Lexer::new(src.to_string(), PathBuf::from(path))
            .tokenize()
            .expect("lex");
        parse(&tokens).expect("parse")
    }

    #[test]
    fn std_io_import_binds_alias() {
        let file = parse_src("import std.io\nfun main() {}\n", "main.rv");
        let mut scope = ScopeStack::new();
        let mut loader = MapLoader::default();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .expect("ok");
        assert_eq!(imports.len(), 1);
        assert!(matches!(
            imports[0].target,
            ImportTarget::StdlibModule { .. }
        ));
        let entry = scope.lookup("io").expect("alias bound");
        assert!(matches!(entry.binding, Binding::ImportAlias(_)));
    }

    #[test]
    fn unknown_std_module_is_unresolved() {
        let file = parse_src("import std.nope\n", "main.rv");
        let mut scope = ScopeStack::new();
        let mut loader = MapLoader::default();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        let err = resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .unwrap_err();
        match err {
            RavenError::Resolve(ResolveError::UnresolvedImport(p), _, _) => {
                assert!(p.contains("nope"));
            }
            other => panic!("expected UnresolvedImport, got {:?}", other),
        }
    }

    #[test]
    fn selector_list_binds_each_selector() {
        let file = parse_src(
            "from std.io import println, eprintln\nfun main() {}\n",
            "main.rv",
        );
        let mut scope = ScopeStack::new();
        let mut loader = MapLoader::default();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .expect("ok");
        let pr = scope.lookup("println").expect("println bound");
        assert!(matches!(pr.binding, Binding::ImportedItem { .. }));
        let ep = scope.lookup("eprintln").expect("eprintln bound");
        assert!(matches!(ep.binding, Binding::ImportedItem { .. }));
    }

    #[test]
    fn unknown_std_selector_names_the_module() {
        let file = parse_src("from std.fs import read_to_string\n", "main.rv");
        let mut scope = ScopeStack::new();
        let mut loader = MapLoader::default();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        let err = resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .unwrap_err();
        let text = format!("{err:?}");
        assert!(
            text.contains("module `std.fs` has no `read_to_string`"),
            "{text}"
        );
        assert!(text.contains("did you mean `read`?"), "{text}");
    }

    #[test]
    fn github_path_records_external_package() {
        let file = parse_src(
            "import \"github.com/martian56/raven-http\" as http\n",
            "main.rv",
        );
        let mut scope = ScopeStack::new();
        let mut loader = MapLoader::default();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .expect("ok");
        assert!(matches!(
            imports[0].target,
            ImportTarget::ExternalPackage { .. }
        ));
        assert!(scope.lookup("http").is_some());
    }

    #[test]
    fn local_import_loads_inner_file_names() {
        let file = parse_src("import \"./helpers\"\nfun main() {}\n", "main.rv");
        let mut loader = MapLoader::default();
        loader.add(
            "./helpers",
            "helpers.rv",
            "fun helper() {}\nclass H { x: int }\n",
        );
        let mut scope = ScopeStack::new();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .expect("ok");
        match &imports[0].target {
            ImportTarget::LocalModule { module_names, .. } => {
                assert!(module_names.contains(&"helper".to_string()));
                assert!(module_names.contains(&"H".to_string()));
            }
            other => panic!("expected LocalModule, got {:?}", other),
        }
    }

    #[test]
    fn cyclic_local_import_is_detected() {
        // a.rv imports ./b; b.rv imports ./a.
        let file = parse_src("import \"./b\"\n", "a.rv");
        let mut loader = MapLoader::default();
        loader.add("./a", "a.rv", "import \"./b\"\n");
        loader.add("./b", "b.rv", "import \"./a\"\n");
        let mut scope = ScopeStack::new();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        in_progress.insert(PathBuf::from("a.rv"));
        let err = resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .unwrap_err();
        match err {
            RavenError::Resolve(ResolveError::CyclicImport(_), _, _) => {}
            other => panic!("expected CyclicImport, got {:?}", other),
        }
    }

    #[test]
    fn shared_dependency_is_walked_once() {
        struct Counting {
            inner: MapLoader,
            loads: HashMap<String, usize>,
        }
        impl SourceLoader for Counting {
            fn load(&mut self, importing: &Path, target: &str) -> Option<LoadedSource> {
                *self.loads.entry(target.to_string()).or_default() += 1;
                self.inner.load(importing, target)
            }
        }
        let file = parse_src("import \"./a\"\nimport \"./b\"\n", "main.rv");
        let mut inner = MapLoader::default();
        inner.add("./a", "a.rv", "import \"./c\"\nfun fa() {}\n");
        inner.add("./b", "b.rv", "import \"./c\"\nfun fb() {}\n");
        inner.add("./c", "c.rv", "import \"./d\"\nfun fc() {}\n");
        inner.add("./d", "d.rv", "fun fd() {}\n");
        let mut loader = Counting {
            inner,
            loads: HashMap::new(),
        };
        let mut scope = ScopeStack::new();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .expect("ok");
        assert_eq!(imports.len(), 2);
        assert_eq!(loader.loads["./c"], 2);
        assert_eq!(loader.loads["./d"], 1);
    }

    #[test]
    fn caching_loader_reads_each_target_once() {
        struct Counting(usize);
        impl SourceLoader for Counting {
            fn load(&mut self, _importing: &Path, target: &str) -> Option<LoadedSource> {
                self.0 += 1;
                Some(LoadedSource {
                    canonical_path: PathBuf::from(target),
                    source: String::new(),
                })
            }
        }
        let mut inner = Counting(0);
        let mut loader = CachingLoader::new(&mut inner);
        for _ in 0..3 {
            loader
                .load(Path::new("dir/main.rv"), "./x")
                .expect("loaded");
        }
        loader
            .load(Path::new("other/main.rv"), "./x")
            .expect("loaded");
        drop(loader);
        assert_eq!(inner.0, 2);
    }

    #[test]
    fn missing_local_file_is_unresolved() {
        let file = parse_src("import \"./gone\"\n", "main.rv");
        let mut loader = MapLoader::default();
        let mut scope = ScopeStack::new();
        let mut imports = Vec::new();
        let mut in_progress = HashSet::new();
        let err = resolve_imports(
            &file,
            &mut scope,
            &mut loader,
            &mut imports,
            &mut in_progress,
        )
        .unwrap_err();
        match err {
            RavenError::Resolve(ResolveError::UnresolvedImport(p), _, _) => {
                assert_eq!(p, "./gone");
            }
            other => panic!("expected UnresolvedImport, got {:?}", other),
        }
    }
}
