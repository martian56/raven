//! Abstract Syntax Tree for the Raven grammar.
//!
//! Each submodule covers one category of node:
//!
//! * `ty`: type expressions
//! * `pattern`: match and let patterns
//! * `expr`: value expressions
//! * `stmt`: statements (assignments, lets, control flow effects)
//! * `decl`: top level items (functions, structs, traits, etc.)
//!
//! Every node carries a `Span` so downstream passes can render errors
//! anchored at the offending source range. The lexer's `Span` type is
//! re exported here for convenience.
//!
//! The grammar this AST encodes is documented in
//! `docs/guide/language-reference.md`.

pub mod decl;
pub mod expr;
pub mod pattern;
pub mod pretty;
pub mod respan;
pub mod stmt;
pub mod ty;
pub mod visit;

pub use decl::*;
pub use expr::*;
pub use pattern::*;
pub use pretty::pretty_file;
pub use stmt::*;
pub use ty::*;

use crate::span::Span;

/// A parsed source file: the sequence of top level items.
#[derive(Debug, Clone, PartialEq)]
pub struct File {
    pub items: Vec<Decl>,
    pub span: Span,
    /// Where the first top-level statement sits, when the file is a script.
    pub script: Option<Span>,
    /// In a script, the targets of the assignments that initialize module
    /// variables. Such an assignment may set a `let`.
    pub script_inits: Vec<Span>,
}
