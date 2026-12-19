//! Cranelift backend for the Raven compiler.
//!
//! The codegen module consumes a fully monomorphized [`MirProgram`]
//! and produces a native relocatable object file. The object is then
//! linked with the `raven-runtime` staticlib by the driver to produce
//! an executable.
//!
//! Scope for the MVP (issue #63): primitives, binary and unary
//! operators on `Int` / `Float` / `Bool`, branches, switches, static
//! function calls, returns, and the `print` intrinsic. Heap allocated
//! values, trait objects, closures, and `defer` are tracked by issues
//! #65, #66, #67, and #68.

pub mod context;
pub mod function;
pub mod intrinsics;
pub mod layout;
pub mod linker;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;

use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_module::{Module, ModuleError};
use cranelift_object::{ObjectBuilder, ObjectModule};

use crate::mir::MirProgram;

pub use context::{JitGlobals, ModuleCx, StructDescriptor};

/// The Cranelift module a program is compiled into: an object file to
/// link, or memory the REPL runs it from.
pub enum Backend {
    Object(Box<ObjectModule>),
    Jit(Box<cranelift_jit::JITModule>),
}

impl std::ops::Deref for Backend {
    type Target = dyn Module;
    fn deref(&self) -> &(dyn Module + 'static) {
        match self {
            Backend::Object(m) => &**m,
            Backend::Jit(m) => &**m,
        }
    }
}

impl std::ops::DerefMut for Backend {
    fn deref_mut(&mut self) -> &mut (dyn Module + 'static) {
        match self {
            Backend::Object(m) => &mut **m,
            Backend::Jit(m) => &mut **m,
        }
    }
}

/// Errors that can surface during codegen.
///
/// Most diagnostics are programmer errors (a deferred construct sneaks
/// past the supported subset) rather than user errors, since the type
/// checker, resolver, and MIR builder have already validated the input
/// program.
#[derive(Debug)]
pub enum CodegenError {
    /// The MIR construct is not yet supported by the backend.
    Unsupported(String),
    /// The Cranelift module API rejected a declaration or definition.
    Module(Box<ModuleError>),
    /// Cranelift's instruction selection failed.
    Codegen(String),
    /// The host target could not be resolved.
    Target(String),
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodegenError::Unsupported(s) => write!(f, "codegen: unsupported MIR construct: {}", s),
            CodegenError::Module(e) => write!(f, "codegen: module error: {}", e),
            CodegenError::Codegen(s) => write!(f, "codegen: instruction selection failed: {}", s),
            CodegenError::Target(s) => write!(f, "codegen: target setup failed: {}", s),
        }
    }
}

impl std::error::Error for CodegenError {}

impl From<ModuleError> for CodegenError {
    fn from(e: ModuleError) -> Self {
        CodegenError::Module(Box::new(e))
    }
}

/// Build a Cranelift target ISA for the host machine.
///
/// Uses the system triple and Cranelift's default optimization flags.
/// Returns a `CodegenError::Target` if Cranelift cannot construct an
/// ISA for the host (effectively impossible on a supported target).
pub fn host_isa() -> Result<Arc<dyn TargetIsa>, CodegenError> {
    let mut flag_builder = settings::builder();
    // Position-independent code is required by most modern linkers and
    // does not cost anything on x86_64; we set it unconditionally.
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| CodegenError::Target(e.to_string()))?;
    let opt = std::env::var("RAVEN_OPT").unwrap_or_else(|_| "speed".into());
    flag_builder
        .set("opt_level", &opt)
        .map_err(|e| CodegenError::Target(e.to_string()))?;
    let tls_model = if cfg!(windows) { "coff" } else { "elf_gd" };
    flag_builder
        .set("tls_model", tls_model)
        .map_err(|e| CodegenError::Target(e.to_string()))?;
    // A frame bigger than a page must touch each page in order, or it can
    // jump past the guard page (a crash on Windows, silent corruption on
    // Linux).
    for (name, value) in [
        ("enable_probestack", "true"),
        ("probestack_strategy", "inline"),
    ] {
        flag_builder
            .set(name, value)
            .map_err(|e| CodegenError::Target(e.to_string()))?;
    }
    let flags = settings::Flags::new(flag_builder);
    let isa_builder = cranelift_native::builder()
        .map_err(|s| CodegenError::Target(format!("native ISA: {}", s)))?;
    isa_builder
        .finish(flags)
        .map_err(|e| CodegenError::Target(e.to_string()))
}

/// Compile a [`MirProgram`] into a relocatable object file.
///
/// Returns the raw object bytes, ready to be written to disk and
/// linked. Use [`compile_to_object`] when the caller already has an
/// ISA; this convenience routine builds the host ISA first.
pub fn compile_program(program: &MirProgram) -> Result<Vec<u8>, CodegenError> {
    let isa = host_isa()?;
    compile_to_object(program, isa)
}

/// Compile a [`MirProgram`] into a relocatable object file using the
/// provided target ISA. Exposed as a thin wrapper so tests can drive
/// the codegen without invoking the host detection.
pub fn compile_to_object(
    program: &MirProgram,
    isa: Arc<dyn TargetIsa>,
) -> Result<Vec<u8>, CodegenError> {
    let builder = ObjectBuilder::new(
        isa,
        "raven-program".as_bytes().to_vec(),
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| CodegenError::Target(e.to_string()))?;
    let module = ObjectModule::new(builder);

    let mut cx = ModuleCx::new(Backend::Object(Box::new(module)));
    define_program(&mut cx, program)?;

    let product = cx.finish();
    product
        .emit()
        .map_err(|e| CodegenError::Codegen(e.to_string()))
}

fn define_program(cx: &mut ModuleCx, program: &MirProgram) -> Result<(), CodegenError> {
    cx.set_repr_c_structs(program.repr_c_structs.clone());
    cx.declare_runtime_imports()?;
    cx.declare_externs(program)?;
    cx.declare_functions(program)?;
    cx.declare_globals(&program.globals)?;
    cx.define_functions(program)
}

/// Resolves a symbol a JIT program imports to its address.
pub type SymbolLookup = Box<dyn Fn(&str) -> Option<*const u8> + Send>;

/// A REPL program compiled into executable memory.
pub struct JitProgram {
    /// Owns the code and data; dropping it would free code that values
    /// built by the program may still point into.
    pub module: cranelift_jit::JITModule,
    /// The `int main(void)` entry shim.
    pub main: *const u8,
    /// Type ids after this program, to seed the next one.
    pub descriptors: std::collections::BTreeMap<String, StructDescriptor>,
    pub next_type_id: u32,
}

/// Compile `program` into memory. `lookup` resolves imported symbols
/// (the runtime's functions and the REPL's global slots) before the
/// platform's own search.
pub fn compile_jit(
    program: &MirProgram,
    globals: JitGlobals,
    descriptors: std::collections::BTreeMap<String, StructDescriptor>,
    next_type_id: u32,
    lookup: SymbolLookup,
) -> Result<JitProgram, CodegenError> {
    let isa = host_isa()?;
    let mut builder =
        cranelift_jit::JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    builder.symbol_lookup_fn(lookup);
    let module = cranelift_jit::JITModule::new(builder);
    let mut cx = ModuleCx::new(Backend::Jit(Box::new(module)));
    cx.set_jit(globals);
    cx.seed_descriptors(descriptors, next_type_id);
    define_program(&mut cx, program)?;
    let descriptors = cx.descriptors().clone();
    let next_type_id = cx.next_type_id();
    let (module, main) = cx.finish_jit()?;
    Ok(JitProgram {
        module,
        main,
        descriptors,
        next_type_id,
    })
}
