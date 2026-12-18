//! Bodies of implicit `Eq`, `Hash` and `ToString` methods, built and
//! resolved only for the impls the type checker finds a use of.

use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Decl, DeclKind, FunctionBody};
use crate::error::RavenError;
use crate::span::Span;

use super::bindings::{Binding, DeclId, ResolutionMap, UseKey};
use super::scope::ScopeStack;
use super::ResolvedFile;

/// The pseudo-file the late bodies' spans point into.
const LATE_LABEL: &str = "<implicit-late>";

#[derive(Debug, Clone, Default)]
pub(crate) struct Late {
    decls: HashMap<usize, Arc<Decl>>,
    uses: rustc_hash::FxHashMap<UseKey, Binding>,
    scope: Option<ScopeStack>,
    next: usize,
}

impl ResolvedFile<'_> {
    /// The binding recorded at `span`, including those of late bodies.
    pub fn binding(&self, span: &Span) -> Option<Binding> {
        if let Some(b) = self.map.lookup(span) {
            return Some(b.clone());
        }
        if span.file.as_os_str() != LATE_LABEL {
            return None;
        }
        self.late
            .borrow()
            .uses
            .get(&UseKey::from_span(span))
            .cloned()
    }

    /// Item `idx` with its implicit method bodies built and resolved, or
    /// `None` when it has none.
    pub fn with_bodies(&self, idx: usize) -> Result<Option<Arc<Decl>>, RavenError> {
        let decl = &self.file.items[idx];
        let DeclKind::Impl(i) = &decl.kind else {
            return Ok(None);
        };
        if !i
            .items
            .iter()
            .any(|f| matches!(f.body, FunctionBody::Implicit(_)))
        {
            return Ok(None);
        }
        if let Some(d) = self.late.borrow().decls.get(&idx) {
            return Ok(Some(d.clone()));
        }
        let mut late = self.late.borrow_mut();
        let mut full = decl.clone();
        let DeclKind::Impl(i) = &mut full.kind else {
            unreachable!("matched an impl above")
        };
        let mut builder = super::derive_ast::Builder::resume(LATE_LABEL, late.next);
        for f in &mut i.items {
            let FunctionBody::Implicit(b) = &f.body else {
                continue;
            };
            let mut m = builder.implicit_method(&b.0);
            for r in &b.0.renames {
                super::stdlib::rewrite_fn(&mut m, r);
            }
            f.body = m.body;
        }
        late.next = builder.used();
        let late = &mut *late;
        let scope = late.scope.get_or_insert_with(|| self.module_scope.clone());
        let before = scope.errors.len();
        let mut map = ResolutionMap::new();
        super::walk::walk_decl(&full, DeclId(idx), scope, &mut map)?;
        if scope.errors.len() > before {
            return Err(scope.errors.swap_remove(before));
        }
        late.uses.extend(
            map.uses
                .into_iter()
                .filter(|(k, _)| k.file.as_os_str() == LATE_LABEL),
        );
        let full = Arc::new(full);
        late.decls.insert(idx, full.clone());
        Ok(Some(full))
    }
}
