//! High level IR (HIR) for the Raven compiler.
//!
//! The HIR is a desugared form of the AST. Source level sugar (`for`
//! loops, `?` propagation, string interpolation, ranges, compound
//! assignment, single expression function bodies) is rewritten into a
//! smaller core. Every HIR node keeps the originating `Span` and, for
//! expressions, the inferred `Ty` from the type checker.

pub mod decl;
pub mod expr;
pub mod lower;
pub mod pattern;
pub mod pretty;
pub mod stmt;
pub mod ty;

#[cfg(test)]
mod tests;

pub use decl::{
    HirEnum, HirExtern, HirExternFn, HirFn, HirImpl, HirItem, HirItemKind, HirStruct, HirTrait,
    HirVariant,
};
pub use expr::{HirArm, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirUnaryOp, InterpolPart};
pub use lower::lower_file;
pub use pattern::{HirFieldPat, HirLiteralPat, HirPattern, HirPatternKind};
pub use pretty::pretty_program;
pub use stmt::{HirAssignTarget, HirStmt, HirStmtKind};
pub use ty::HirTy;

use crate::span::Span;

/// Source name of the synthesized function that initializes all mutable
/// module-level globals, in declaration order. Lowering appends it, MIR marks
/// it a root, and codegen calls it from the program entry shim before `main`.
pub const GLOBALS_INIT_FN: &str = "__raven_init_globals";

/// The REPL's entry point, which runs `main` on a goroutine guarded
/// against panics.
pub const REPL_ENTRY_FN: &str = "__repl_entry";

/// One Raven source file after HIR lowering.
#[derive(Debug, Clone)]
pub struct HirProgram {
    pub items: Vec<HirItem>,
    pub span: Span,
}
