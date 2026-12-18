//! Lexical scope stack used by the resolver.
//!
//! Scopes are a linked list of frames, each holding a `name -> Binding`
//! map and a [`ScopeKind`] tag. Lookups walk innermost to outermost and
//! return the first match (shadowing). Inserting a name that already
//! exists in the same frame is reported as a duplicate declaration.

use std::collections::HashMap;

use crate::error::{RavenError, ResolveError};
use crate::span::Span;

use super::bindings::Binding;

/// What kind of scope a frame represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    /// File level scope: top level items and import aliases.
    Module,
    /// An `impl` block. Provides `Self` and (for methods) `self`.
    Impl,
    /// A function body. Holds parameters and generic parameters.
    Function,
    /// A `{ ... }` block expression.
    Block,
    /// A pattern binding scope (match arm, for head, let pattern body).
    Pattern,
}

/// One frame on the scope stack.
#[derive(Debug, Clone)]
pub struct Scope {
    pub kind: ScopeKind,
    pub names: HashMap<String, ScopeEntry>,
    /// The body of a lambda, which captures outer locals by value.
    pub lambda: bool,
}

/// One entry in a [`Scope`].
#[derive(Debug, Clone)]
pub struct ScopeEntry {
    pub binding: Binding,
    /// Where the name was first declared. Used for the
    /// `DuplicateDeclaration` error and for the resolved use map.
    pub declared_at: Span,
}

impl Scope {
    /// Construct an empty scope of the given kind.
    pub fn new(kind: ScopeKind) -> Self {
        Scope {
            kind,
            names: HashMap::new(),
            lambda: false,
        }
    }
}

/// A stack of scopes. The innermost frame is the last element.
#[derive(Debug, Clone, Default)]
pub struct ScopeStack {
    frames: Vec<Scope>,
    /// Identifiers a macro template introduced as free (definition-site)
    /// names, by file and start offset. These resolve against the module
    /// scope, not the call-site locals, so a caller cannot capture them.
    /// Populated by the macro expander and carried through to resolution.
    def_sites: crate::macros::DefSites,
    /// Unresolved names found so far. They do not stop the walk, so one
    /// compile reports every unknown name in the file.
    pub(crate) errors: Vec<RavenError>,
    /// Field names of each class in the file, for `self.` hints.
    pub(crate) class_fields: HashMap<String, Vec<String>>,
    /// Fields and methods of the type whose `impl` is being walked.
    pub(crate) self_members: Option<(Vec<String>, Vec<String>)>,
}

impl ScopeStack {
    /// Construct a stack with a single empty `Module` frame.
    pub fn new() -> Self {
        ScopeStack {
            frames: vec![Scope::new(ScopeKind::Module)],
            def_sites: crate::macros::DefSites::new(),
            errors: Vec::new(),
            class_fields: HashMap::new(),
            self_members: None,
        }
    }

    /// Record the macro definition-site identifiers (by file and start).
    pub fn set_def_sites(&mut self, def_sites: crate::macros::DefSites) {
        self.def_sites = def_sites;
    }

    /// True when the identifier at `span` was introduced free by a macro
    /// template, so it resolves at the macro's definition (module) scope.
    pub fn is_def_site(&self, span: &Span) -> bool {
        // A copied node (a trait default method in an impl) keeps the
        // definition site of the node it copies.
        self.def_sites.contains(&(span.file.clone(), span.start))
            || (span.copy_id() != 0
                && self
                    .def_sites
                    .contains(&(span.file.clone(), span.source_start())))
    }

    /// Look up `name` in the module scope only (the outermost frame, which
    /// holds top-level items and imports). Used to resolve a macro template's
    /// free identifier at its definition site, skipping call-site locals.
    pub fn lookup_module(&self, name: &str) -> Option<&ScopeEntry> {
        self.frames.first().and_then(|f| f.names.get(name))
    }

    /// Push a fresh frame of the given kind.
    pub fn push(&mut self, kind: ScopeKind) {
        self.frames.push(Scope::new(kind));
    }

    /// Push the frame for a lambda body.
    pub fn push_lambda(&mut self) {
        let mut frame = Scope::new(ScopeKind::Function);
        frame.lambda = true;
        self.frames.push(frame);
    }

    /// True when `name` is a local bound outside the innermost lambda, so the
    /// lambda holds a copy of it. Module-level names are shared, not copied.
    pub fn is_captured_local(&self, name: &str) -> bool {
        let mut inside_lambda = false;
        for (i, frame) in self.frames.iter().enumerate().rev() {
            if frame.names.contains_key(name) {
                return inside_lambda && i > 0;
            }
            inside_lambda |= frame.lambda;
        }
        false
    }

    /// Pop the innermost frame. Panics if only the root remains; this is
    /// a resolver bug rather than a user error.
    pub fn pop(&mut self) {
        assert!(self.frames.len() > 1, "cannot pop the module scope");
        self.frames.pop();
    }

    /// The current innermost scope kind.
    pub fn current_kind(&self) -> ScopeKind {
        self.frames.last().expect("scope stack is never empty").kind
    }

    /// Insert a new binding into the innermost frame. Returns
    /// `DuplicateDeclaration` if the name is already present there.
    pub fn insert(
        &mut self,
        name: &str,
        binding: Binding,
        declared_at: Span,
    ) -> Result<(), RavenError> {
        let top = self.frames.last_mut().expect("scope stack is never empty");
        if let Some(prev) = top.names.get(name) {
            return Err(RavenError::resolve(
                ResolveError::DuplicateDeclaration {
                    name: name.to_string(),
                    first_span: prev.declared_at.clone(),
                },
                declared_at,
            ));
        }
        top.names.insert(
            name.to_string(),
            ScopeEntry {
                binding,
                declared_at,
            },
        );
        Ok(())
    }

    /// Insert a binding, but allow shadowing (used by `let` inside
    /// blocks and pattern bindings, which shadow outer names but never
    /// conflict at module level).
    pub fn insert_shadowing(&mut self, name: &str, binding: Binding, declared_at: Span) {
        let top = self.frames.last_mut().expect("scope stack is never empty");
        top.names.insert(
            name.to_string(),
            ScopeEntry {
                binding,
                declared_at,
            },
        );
    }

    /// Look up `name` starting from the innermost frame.
    pub fn lookup(&self, name: &str) -> Option<&ScopeEntry> {
        for frame in self.frames.iter().rev() {
            if let Some(entry) = frame.names.get(name) {
                return Some(entry);
            }
        }
        None
    }

    /// True if any enclosing frame is an `Impl` scope.
    pub fn in_impl(&self) -> bool {
        self.frames.iter().any(|f| f.kind == ScopeKind::Impl)
    }

    /// Every name visible from the innermost frame.
    pub fn visible_names(&self) -> impl Iterator<Item = &str> {
        self.frames
            .iter()
            .flat_map(|f| f.names.keys())
            .map(String::as_str)
    }

    /// Borrow the module (root) frame's name map.
    pub fn module_names(&self) -> &HashMap<String, ScopeEntry> {
        &self.frames[0].names
    }
}

#[cfg(test)]
mod scope_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::super::bindings::{Binding, DeclId};
    use super::*;

    fn span(start: usize, end: usize) -> Span {
        Span::new(
            Arc::new(PathBuf::from("test.rv")),
            start,
            end,
            1,
            (start as u32) + 1,
        )
    }

    #[test]
    fn root_frame_is_module() {
        let s = ScopeStack::new();
        assert_eq!(s.current_kind(), ScopeKind::Module);
    }

    #[test]
    fn push_and_pop_changes_kind() {
        let mut s = ScopeStack::new();
        s.push(ScopeKind::Function);
        assert_eq!(s.current_kind(), ScopeKind::Function);
        s.pop();
        assert_eq!(s.current_kind(), ScopeKind::Module);
    }

    #[test]
    fn insert_then_lookup_returns_binding() {
        let mut s = ScopeStack::new();
        s.insert("foo", Binding::Function(DeclId(0)), span(0, 3))
            .unwrap();
        let entry = s.lookup("foo").expect("should resolve");
        assert!(matches!(entry.binding, Binding::Function(DeclId(0))));
    }

    #[test]
    fn duplicate_in_same_frame_is_error() {
        let mut s = ScopeStack::new();
        s.insert("foo", Binding::Function(DeclId(0)), span(0, 3))
            .unwrap();
        let err = s
            .insert("foo", Binding::Function(DeclId(1)), span(10, 13))
            .unwrap_err();
        match err {
            RavenError::Resolve(ResolveError::DuplicateDeclaration { name, .. }, _, _) => {
                assert_eq!(name, "foo");
            }
            other => panic!("expected DuplicateDeclaration, got {:?}", other),
        }
    }

    #[test]
    fn inner_scope_shadows_outer() {
        let mut s = ScopeStack::new();
        s.insert("x", Binding::Function(DeclId(0)), span(0, 1))
            .unwrap();
        s.push(ScopeKind::Block);
        s.insert_shadowing("x", Binding::Local(span(10, 11)), span(10, 11));
        let entry = s.lookup("x").unwrap();
        assert!(matches!(entry.binding, Binding::Local(_)));
        s.pop();
        let entry = s.lookup("x").unwrap();
        assert!(matches!(entry.binding, Binding::Function(_)));
    }

    #[test]
    fn in_impl_detects_enclosing_impl_frame() {
        let mut s = ScopeStack::new();
        assert!(!s.in_impl());
        s.push(ScopeKind::Impl);
        s.push(ScopeKind::Function);
        s.push(ScopeKind::Block);
        assert!(s.in_impl());
    }
}
