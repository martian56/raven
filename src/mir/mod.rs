//! Mid-level IR (MIR) for the Raven compiler.
//!
//! The MIR is a control-flow graph of basic blocks with named locals.
//! Every operation reads from a local and writes to a local; nested
//! expressions are gone. Generic functions are monomorphized once per
//! distinct concrete type-argument tuple reachable from the program
//! roots.

pub mod bce;
pub mod builder;
pub mod copyprop;
pub mod devirt;
pub mod inline;
pub mod intrinsics;
pub mod ir;
pub mod lower;
pub mod mono;
pub mod pretty;
pub mod shake;
pub mod ty;
pub mod visit;

#[cfg(test)]
mod tests;

pub use ir::{
    ListMethodOp, MirBinOp, MirBlock, MirBlockId, MirConstant, MirExternFn, MirFnRef, MirFunction,
    MirLocal, MirLocalDecl, MirOperand, MirProgram, MirRvalue, MirStatement, MirTerminator,
    MirUnOp, ReflectField, ReflectType, ReprCField, ReprCFieldKind, ReprCLayout,
};
pub use pretty::pretty_program;

/// The method name HIR uses for an implicit int to float promotion (`2 ** 0.5`).
/// It always lowers to a cast; a user `to_float` never replaces it.
pub const PROMOTE_TO_FLOAT: &str = "__promote_float";
pub use ty::{MirFfiTy, MirType};

/// Methods every `dyn Trait` vtable carries for the prelude traits, in
/// header order. A trait object prints, compares, and hashes through them.
pub const DYN_HEADER: [&str; 3] = ["to_string", "equals", "hash"];

/// Vtable slot of `DYN_HEADER[i]`: slot 0 holds the concrete type id and
/// slot 1 the type's default text.
pub const fn dyn_header_slot(i: usize) -> usize {
    2 + i
}

/// Vtable slot of the first trait method.
pub const DYN_METHODS_START: usize = 2 + DYN_HEADER.len();

use crate::error::RavenError;
use crate::hir::HirProgram;

/// Lower an entire HIR program to MIR, monomorphizing every reachable
/// generic function.
pub fn lower_program(hir: &HirProgram) -> Result<MirProgram, RavenError> {
    let mut program = mono::monomorphize(hir)?;
    shake::remove_unreachable(&mut program);
    Ok(program)
}
