//! Name resolution for the Raven compiler.
//!
//! The resolver walks an [`crate::ast::File`], binds every identifier
//! use to the declaration it refers to, and resolves every import to
//! its target. The output is a [`ResolvedFile`] that pairs the
//! original AST with a [`ResolutionMap`] and the resolved import list.

pub mod bindings;
pub(crate) mod classbody;
pub mod derive;
mod derive_ast;
pub mod imports;
pub(crate) mod inherit;
pub mod items;
mod late;
pub mod scope;
pub mod stdlib;
pub(crate) mod sugar;
pub(crate) mod supertraits;
pub mod walk;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use crate::ast::File;
use crate::error::RavenError;

pub use bindings::{
    Binding, DeclId, ImportId, ImportTarget, ResolutionMap, ResolvedImport, UseKey,
};
pub use imports::{
    reject_package_imports, unresolvable_package_import, FsLoader, GithubPath, LoadedSource,
    SourceLoader, STDLIB_MODULES,
};
pub use scope::{Scope, ScopeKind, ScopeStack};
pub use stdlib::{
    expand_file_macros, expand_with_stdlib, expand_with_stdlib_ctx, external_module_key,
    local_module_key, mangle_external_fn, mangle_local_fn, mangle_stdlib_fn, PackageContext,
};

/// The resolver output for a single file.
///
/// The resolver borrows the AST during walking but does not mutate it
/// or take ownership; the [`File`] is re exposed here for convenience.
#[derive(Debug, Clone)]
pub struct ResolvedFile<'a> {
    pub file: &'a File,
    /// Bindings of the source and of every generated body except the
    /// implicit ones built on demand; [`ResolvedFile::binding`] sees both.
    pub map: ResolutionMap,
    pub module_scope: ScopeStack,
    pub(crate) late: std::cell::RefCell<late::Late>,
}

/// Resolve `file` using `loader` for any local imports it contains.
///
/// Returns a [`ResolvedFile`] on success or the first
/// [`RavenError::Resolve`] encountered. The function is the canonical
/// entry point for the resolver; downstream stages should call it once
/// per source file.
pub fn resolve_file<'a>(
    file: &'a File,
    loader: &mut dyn SourceLoader,
) -> Result<ResolvedFile<'a>, RavenError> {
    resolve_file_ctx(file, loader, None, Default::default())
}

/// Resolve `file` like [`resolve_file`], additionally binding external
/// (`github.com/...`) import selectors to the `ext.`-namespaced symbols
/// the expander merged from the rvpm cache. When `ctx` is `None`, external
/// imports stay deferred exactly as before.
pub fn resolve_file_ctx<'a>(
    file: &'a File,
    loader: &mut dyn SourceLoader,
    ctx: Option<&PackageContext>,
    macro_def_sites: crate::macros::DefSites,
) -> Result<ResolvedFile<'a>, RavenError> {
    resolve_file_ctx_all(file, loader, ctx, macro_def_sites).map_err(|mut es| es.remove(0))
}

/// Resolve `file` like [`resolve_file_ctx`], reporting every unresolved
/// name in the file instead of only the first.
pub fn resolve_file_ctx_all<'a>(
    file: &'a File,
    loader: &mut dyn SourceLoader,
    ctx: Option<&PackageContext>,
    macro_def_sites: crate::macros::DefSites,
) -> Result<ResolvedFile<'a>, Vec<RavenError>> {
    let (resolved, errors) = resolve_file_partial(file, loader, ctx, macro_def_sites)?;
    if errors.is_empty() {
        Ok(resolved)
    } else {
        Err(errors)
    }
}

/// Resolve `file` and return the resolution alongside the unresolved-name
/// errors the body walk recovered from. Fails outright only when collecting
/// items or resolving imports fails.
pub fn resolve_file_partial<'a>(
    file: &'a File,
    loader: &mut dyn SourceLoader,
    ctx: Option<&PackageContext>,
    macro_def_sites: crate::macros::DefSites,
) -> Result<(ResolvedFile<'a>, Vec<RavenError>), Vec<RavenError>> {
    let mut scope = ScopeStack::new();
    scope.set_def_sites(macro_def_sites);
    let mut map = ResolutionMap::new();
    let mut imports_out = Vec::new();
    let mut in_progress: HashSet<std::path::PathBuf> = HashSet::new();
    in_progress.insert((*file.span.file).clone());

    // Pass 1a: collect every top level item into the module scope.
    items::collect_items(file, &mut scope).map_err(|e| vec![e])?;

    // Pass 1b: resolve imports and merge their bindings into the same
    // module scope.
    let mut loader = imports::CachingLoader::new(loader);
    imports::resolve_imports_ctx(
        file,
        &mut scope,
        &mut loader,
        &mut imports_out,
        &mut in_progress,
        ctx,
    )
    .map_err(|e| vec![e])?;
    map.imports = imports_out;

    // Pass 2: walk every body, binding identifier uses.
    let walked = walk::walk_file(file, &mut scope, &mut map);
    let mut errors = std::mem::take(&mut scope.errors);
    if let Err(e) = walked {
        errors.push(e);
    }
    errors.sort_by_key(|e| e.span().start);
    Ok((
        ResolvedFile {
            file,
            map,
            module_scope: scope,
            late: Default::default(),
        },
        errors,
    ))
}
