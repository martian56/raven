//! Per module Cranelift state shared across all functions in a
//! `MirProgram`.
//!
//! The [`ModuleCx`] owns the Cranelift `ObjectModule`, the function
//! symbol table, the string literal interning table, and the
//! declarations for the runtime intrinsics the backend needs.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use cranelift_codegen::ir::{types, AbiParam, ArgumentPurpose, InstBuilder, Signature, Type};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::Context;

/// `TAG_STRING` in the runtime's object header.
const STATIC_STRING_TAG: u32 = 0x01;
/// The runtime's `ASCII` bit of a string header's `cap`.
const STATIC_STRING_ASCII: u32 = 1 << 29;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::ObjectProduct;

use super::Backend;

use crate::mir::{MirFunction, MirProgram, MirType, ReprCLayout};

use super::function::FunctionLowering;
use super::intrinsics;
use super::CodegenError;

/// One registered struct or enum type: the descriptor id passed to
/// `raven_struct_register` and the GC pointer bitmask for its slots.
#[derive(Clone, Copy)]
pub struct StructDescriptor {
    pub type_id: u32,
    pub ptr_mask: u64,
}

/// Resolved data symbols for one type's reflection metadata. The main shim
/// loads each symbol's address and passes them to `raven_type_register`.
struct ReflectRegistration {
    type_id: u32,
    name_id: DataId,
    is_struct: bool,
    field_count: u32,
    /// Pointer array of field-name C strings, `None` for a non-struct.
    names_arr: Option<DataId>,
    /// `u32` array of field type ids, `None` when there are no fields.
    type_ids_arr: Option<DataId>,
    /// `u32` array of per-field GC flags, `None` when there are no fields.
    gc_arr: Option<DataId>,
}

/// A `ReflectRegistration` whose data symbols have been resolved to
/// in-function global values, ready for the shim builder to load.
struct ResolvedReflect {
    type_id: u32,
    name: cranelift_codegen::ir::GlobalValue,
    is_struct: bool,
    field_count: u32,
    names: Option<cranelift_codegen::ir::GlobalValue>,
    type_ids: Option<cranelift_codegen::ir::GlobalValue>,
    gc: Option<cranelift_codegen::ir::GlobalValue>,
}

/// Per module Cranelift state.
///
/// The struct deliberately keeps the `ObjectModule` private; every
/// declaration goes through one of the typed helpers so the symbol
/// table stays in sync with what Cranelift has been told about.
pub struct ModuleCx {
    module: Backend,
    /// Set for a REPL program compiled in memory.
    jit: Option<JitGlobals>,
    /// Cranelift function ids keyed by the MIR mangled name.
    functions: HashMap<String, FuncId>,
    /// Runtime intrinsic function ids keyed by their C symbol name.
    runtime: HashMap<&'static str, FuncId>,
    /// Parameter types of each declared extern C function, keyed by its
    /// raw C symbol name. A call site uses these to coerce each argument
    /// to the C ABI machine width before the direct call.
    extern_params: HashMap<String, Vec<MirType>>,
    /// Return type of each declared extern C function, keyed by its raw C
    /// symbol name. A call site uses it to marshal a by-value struct
    /// return back into a Raven heap struct.
    extern_rets: HashMap<String, MirType>,
    /// Raw C symbol names of the variadic extern functions. A call to one
    /// builds a per-call signature and dispatches through `call_indirect`,
    /// since the fixed declared signature cannot carry the extra arguments.
    variadic_externs: std::collections::HashSet<String>,
    /// Parameter types of each declared Raven function, keyed by its
    /// mangled name. A call site uses these to coerce each argument to the
    /// callee's parameter machine width (for example a native `Int` passed
    /// to a `CInt` parameter narrows from i64 to i32), matching how extern
    /// arguments are coerced.
    fn_params: HashMap<String, Vec<MirType>>,
    /// Interned string literal data ids keyed by the literal's bytes.
    strings: BTreeMap<Vec<u8>, DataId>,
    static_strings: BTreeMap<Vec<u8>, DataId>,
    /// Counter for unique data symbol names.
    string_counter: u32,
    /// The C entry shim and the Raven `main` it wraps, recorded during
    /// declaration so the bodies can be emitted after every Raven
    /// function is in the symbol table. `None` when the program has no
    /// `main` (for example a unit test compiling a fragment).
    main_entry: Option<MainEntry>,
    /// Struct and enum type descriptors keyed by a stable type name.
    /// Each distinct heap aggregate type gets one descriptor id; the
    /// `main` shim registers every descriptor with the collector before
    /// running the program so a struct is always traceable.
    descriptors: BTreeMap<String, StructDescriptor>,
    /// Per-variant GC pointer masks for enum types, keyed by the enum's type id
    /// and then by variant discriminant. An enum is traced by its active
    /// variant's mask (selected at run time by the discriminant), not the union
    /// of every variant, so a scalar payload sharing a slot with a pointer
    /// payload in another variant is not mistaken for a pointer.
    enum_variants: BTreeMap<u32, BTreeMap<u32, u64>>,
    /// Pointer bits for slots past 63, keyed by `(type_id, variant)` (variant 0
    /// for a struct). Only types wider than 64 slots appear here.
    wide_masks: BTreeMap<(u32, u32), Vec<u64>>,
    /// Counter handing out the next struct descriptor id.
    next_type_id: u32,
    /// Emitted vtables keyed by `<concrete_type>$<trait>`. Each value is
    /// the read-only data symbol holding the method pointer slots in the
    /// trait's declaration order. Interned so one `(type, trait)` pair
    /// shares a single vtable across every coercion site.
    vtables: HashMap<String, DataId>,
    /// Counter handing out unique vtable data symbol names.
    vtable_counter: u32,
    gc_stop_flag: Option<DataId>,
    frame_chain: Option<DataId>,
    chain_accessor: Option<FuncId>,
    unit_variants: HashMap<String, DataId>,
    /// Counter handing out unique reflection-metadata data symbol names.
    reflect_counter: u32,
    /// C layouts of `@repr(C)` structs, keyed by mangled struct name. A
    /// call site marshals a struct argument or return against this layout
    /// when crossing the C ABI by value. Empty when the program declares
    /// no by-value FFI structs.
    repr_c_structs: HashMap<String, ReprCLayout>,
    /// Data slot of each mutable module-level global, keyed by its mangled
    /// symbol. A `GlobalLoad`/`StoreGlobal` reads or writes the slot.
    globals: HashMap<String, DataId>,
    /// Data slots of the heap-valued globals, in declaration order. The
    /// `main` shim pushes each as a permanent GC root before running the
    /// global initializers, so a heap value stored into one stays reachable.
    global_roots: Vec<DataId>,
    /// Source locations interned for panic reports, as (file, line, function
    /// name). The index into this list is the location id compiled code
    /// passes to `raven_panic_at`.
    locs: Vec<LocKey>,
    loc_ids: HashMap<LocKey, u32>,
    /// The location id in effect while lowering.
    cur_loc: u32,
    /// Per compiled function: its id, display name, code size, and the
    /// (code offset, location id) runs Cranelift reported for it.
    debug_funcs: Vec<DebugFunc>,
}

/// How a JIT-compiled REPL program reaches the session's state.
#[derive(Default)]
pub struct JitGlobals {
    /// Globals whose slots the REPL owns. They are imported rather than
    /// defined, and the REPL roots them itself.
    pub external: std::collections::HashSet<String>,
}

/// The exported `main` shim plus the Raven `main` it dispatches to.
struct MainEntry {
    /// The exported `int main(void)` symbol the C runtime starts.
    shim: FuncId,
    /// The internal symbol holding the user's Raven `main` body.
    raven_main: FuncId,
}

/// Symbol name for the user's Raven `main` body. The exported `main`
/// the C runtime calls is a thin shim that invokes this and returns a
/// deterministic `0` exit code, since the Raven entry point returns
/// unit and the C runtime would otherwise read an uninitialized
/// register as the process status.
const RAVEN_MAIN_SYMBOL: &str = "__raven_main";

type LocKey = (Arc<PathBuf>, u32, Arc<str>);
type DebugFunc = (FuncId, String, u32, Vec<(u32, u32)>);

/// Location id meaning "unknown"; also Cranelift's default source location.
pub const NO_LOC: u32 = u32::MAX;

/// `file` as a panic report shows it: relative to the directory the compiler
/// ran in when it is inside it, with forward slashes.
/// `cwd` lists the directory as given and canonicalized, since the file may
/// be spelled either way (a Windows temp path can be a short 8.3 name).
fn display_path(file: &std::path::Path, cwd: &[PathBuf]) -> String {
    let plain = |p: &std::path::Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        s.strip_prefix("//?/").map(str::to_string).unwrap_or(s)
    };
    let file = plain(file);
    for dir in cwd.iter().map(|d| plain(d)) {
        let dir = dir.trim_end_matches('/');
        if let Some(rest) = file.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) {
            return rest.to_string();
        }
    }
    file
}

fn push_run(runs: &mut Vec<(u32, u32)>, start: u32, loc: u32) {
    match runs.last_mut() {
        Some(last) if last.1 == loc => {}
        Some(last) if last.0 == start => last.1 = loc,
        _ => runs.push((start, loc)),
    }
}

impl ModuleCx {
    /// Build a fresh context wrapping `module`.
    pub fn new(module: Backend) -> Self {
        Self {
            module,
            jit: None,
            functions: HashMap::new(),
            runtime: HashMap::new(),
            extern_params: HashMap::new(),
            extern_rets: HashMap::new(),
            variadic_externs: std::collections::HashSet::new(),
            fn_params: HashMap::new(),
            strings: BTreeMap::new(),
            static_strings: BTreeMap::new(),
            string_counter: 0,
            main_entry: None,
            descriptors: BTreeMap::new(),
            enum_variants: BTreeMap::new(),
            wide_masks: BTreeMap::new(),
            next_type_id: 0,
            vtables: HashMap::new(),
            vtable_counter: 0,
            gc_stop_flag: None,
            frame_chain: None,
            chain_accessor: None,
            unit_variants: HashMap::new(),
            reflect_counter: 0,
            repr_c_structs: HashMap::new(),
            globals: HashMap::new(),
            global_roots: Vec::new(),
            locs: Vec::new(),
            loc_ids: HashMap::new(),
            cur_loc: NO_LOC,
            debug_funcs: Vec::new(),
        }
    }

    /// Compile for the REPL: imported globals, and no thread-local data.
    pub fn set_jit(&mut self, globals: JitGlobals) {
        self.jit = Some(globals);
    }

    /// Start type ids from an earlier program's, so a REPL session gives
    /// a type the same id in every program it compiles. New ids start at
    /// `next_id`, which never goes back: an id dropped for a redefined
    /// type may still be on old values.
    pub fn seed_descriptors(
        &mut self,
        descriptors: BTreeMap<String, StructDescriptor>,
        next_id: u32,
    ) {
        self.next_type_id = descriptors
            .values()
            .map(|d| d.type_id + 1)
            .max()
            .unwrap_or(0)
            .max(next_id);
        self.descriptors = descriptors;
    }

    pub fn descriptors(&self) -> &BTreeMap<String, StructDescriptor> {
        &self.descriptors
    }

    pub fn next_type_id(&self) -> u32 {
        self.next_type_id
    }

    /// Intern `loc` as compiled into the current function.
    pub fn intern_loc(&mut self, loc: &crate::mir::ir::MirLoc) -> u32 {
        let key = (loc.file.clone(), loc.line, loc.func.clone());
        if let Some(&id) = self.loc_ids.get(&key) {
            return id;
        }
        let id = self.locs.len() as u32;
        self.locs.push(key.clone());
        self.loc_ids.insert(key, id);
        id
    }

    /// The source location id panic sites lowered now report.
    pub fn current_loc(&self) -> u32 {
        self.cur_loc
    }

    pub fn set_current_loc(&mut self, id: u32) {
        self.cur_loc = id;
    }

    /// Declare a writable data slot for every mutable module-level global and
    /// record the heap-valued ones for rooting. Each slot is pointer-width and
    /// zero-initialized, so a heap global starts as a null (safely scannable)
    /// root until its initializer runs.
    pub fn declare_globals(
        &mut self,
        globals: &[crate::mir::ir::MirGlobal],
    ) -> Result<(), CodegenError> {
        for g in globals {
            if self
                .jit
                .as_ref()
                .is_some_and(|j| j.external.contains(&g.name))
            {
                let id = self
                    .module
                    .declare_data(&g.name, Linkage::Import, true, false)?;
                self.globals.insert(g.name.clone(), id);
                continue;
            }
            let id = self
                .module
                .declare_data(&g.name, Linkage::Local, true, false)?;
            let mut desc = DataDescription::new();
            desc.define(vec![0u8; 8].into_boxed_slice());
            desc.set_align(8);
            self.module.define_data(id, &desc)?;
            self.globals.insert(g.name.clone(), id);
            if crate::codegen::layout::is_gc_pointer(&g.ty) {
                self.global_roots.push(id);
            }
        }
        Ok(())
    }

    /// The runtime's `RAVEN_GC_STOP_PENDING` flag, imported on first use.
    pub fn gc_stop_flag(&mut self) -> Result<DataId, CodegenError> {
        if let Some(id) = self.gc_stop_flag {
            return Ok(id);
        }
        let id = self
            .module
            .declare_data("RAVEN_GC_STOP_PENDING", Linkage::Import, true, false)?;
        self.gc_stop_flag = Some(id);
        Ok(id)
    }

    /// The rooted slot caching the one shared value of a payload-less enum
    /// variant, defined on first use.
    pub fn unit_variant_slot(
        &mut self,
        enum_mangle: &str,
        variant: usize,
    ) -> Result<DataId, CodegenError> {
        let key: String = format!("__raven_unit_{enum_mangle}_{variant}")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        if let Some(id) = self.unit_variants.get(&key) {
            return Ok(*id);
        }
        let id = self
            .module
            .declare_data(&key, Linkage::Local, true, false)?;
        let mut desc = DataDescription::new();
        desc.define(vec![0u8; 8].into_boxed_slice());
        desc.set_align(8);
        self.module.define_data(id, &desc)?;
        self.global_roots.push(id);
        self.unit_variants.insert(key, id);
        Ok(id)
    }

    /// The thread-local head of the GC root record chain, defined on first use.
    pub fn frame_chain(&mut self) -> Result<DataId, CodegenError> {
        if let Some(id) = self.frame_chain {
            return Ok(id);
        }
        let id = self
            .module
            .declare_data("__raven_frame_chain", Linkage::Local, true, true)?;
        let mut desc = DataDescription::new();
        desc.define(vec![0u8; 8].into_boxed_slice());
        desc.set_align(8);
        self.module.define_data(id, &desc)?;
        self.frame_chain = Some(id);
        Ok(id)
    }

    /// A function returning the calling thread's address of the chain head,
    /// defined on first use. The runtime calls it to reach the chain, and a
    /// function's return path calls it to unlink its record: a goroutine can
    /// park in a callee and resume on another worker thread, so the address
    /// taken at entry may belong to a different thread by then. A call is
    /// used because Cranelift treats `tls_value` as pure and would reuse the
    /// entry's value.
    pub fn chain_accessor(&mut self) -> Result<FuncId, CodegenError> {
        if let Some(id) = self.chain_accessor {
            return Ok(id);
        }
        let ptr = self.pointer_type();
        if self.jit.is_some() {
            let sig = self.make_sig(&[], &[ptr]);
            let id =
                self.module
                    .declare_function("raven_gc_chain_head_slot", Linkage::Import, &sig)?;
            self.chain_accessor = Some(id);
            return Ok(id);
        }
        let chain = self.frame_chain()?;
        let mut sig = Signature::new(self.module.target_config().default_call_conv);
        sig.returns.push(AbiParam::new(ptr));
        let id = self
            .module
            .declare_function("__raven_frame_chain_addr", Linkage::Local, &sig)?;
        let mut ctx = Context::new();
        ctx.func.signature = sig;
        let gv = self.module.declare_data_in_func(chain, &mut ctx.func);
        let mut fb = FunctionBuilderContext::new();
        {
            let frontend = self.module.isa().frontend_config();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let block = builder.create_block();
            builder.switch_to_block(block);
            builder.seal_block(block);
            let addr = builder.ins().tls_value(ptr, gv);
            builder.ins().return_(&[addr]);
            builder.finalize(frontend);
        }
        self.module
            .define_function(id, &mut ctx)
            .map_err(|e| CodegenError::Codegen(format!("define chain accessor: {}", e)))?;
        self.chain_accessor = Some(id);
        Ok(id)
    }

    /// A wrapper around `raven_gc_safepoint` that saves every register it
    /// touches, so a loop that polls the safepoint keeps its values in
    /// registers instead of spilling them around the (rarely taken) call.
    fn define_safepoint_thunk(&mut self) -> Result<(), CodegenError> {
        let target = self
            .runtime_id(intrinsics::RUNTIME_GC_SAFEPOINT)
            .expect("safepoint declared first");
        let sig = Signature::new(CallConv::PreserveAll);
        let id = self
            .module
            .declare_function(intrinsics::SAFEPOINT_THUNK, Linkage::Local, &sig)?;
        let mut ctx = Context::new();
        ctx.func.signature = sig;
        let callee = self.module.declare_func_in_func(target, &mut ctx.func);
        let mut fb = FunctionBuilderContext::new();
        {
            let frontend = self.module.isa().frontend_config();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb);
            let block = builder.create_block();
            builder.switch_to_block(block);
            builder.seal_block(block);
            builder.ins().call(callee, &[]);
            builder.ins().return_(&[]);
            builder.finalize(frontend);
        }
        self.module
            .define_function(id, &mut ctx)
            .map_err(|e| CodegenError::Codegen(format!("define safepoint thunk: {}", e)))?;
        self.runtime.insert(intrinsics::SAFEPOINT_THUNK, id);
        Ok(())
    }

    /// The data slot of a mutable module-level global, by its mangled symbol.
    pub fn global_data(&self, name: &str) -> Option<DataId> {
        self.globals.get(name).copied()
    }

    /// Record the program's `@repr(C)` struct layouts for the call sites
    /// that marshal a by-value struct across the C ABI.
    pub fn set_repr_c_structs(&mut self, layouts: HashMap<String, ReprCLayout>) {
        self.repr_c_structs = layouts;
    }

    /// The C layout of the `@repr(C)` struct named by `mangle`, if any.
    pub fn repr_c_layout(&self, mangle: &str) -> Option<&ReprCLayout> {
        self.repr_c_structs.get(mangle)
    }

    /// Intern and emit the vtable for a `(concrete_type, trait)` pair.
    ///
    /// `key` is the stable identity `<concrete_type_mangle>$<trait>`.
    /// `method_symbols` is the list of method symbols (the concrete
    /// type's implementations) in the trait's declaration order, which is
    /// the vtable's slot order. The first call emits a read-only data
    /// object with one pointer-sized slot per method, each carrying a
    /// relocation to the method symbol; later calls return the same id.
    ///
    /// Method symbols must already be declared as functions (they are,
    /// because every reachable impl method is in the function table).
    ///
    /// The vtable opens with a fixed header (see `crate::mir::DYN_HEADER`):
    /// the concrete type id, a static `String` naming the type for the
    /// default `to_string`, then the concrete type's `to_string`, `equals`
    /// and `hash`, each null when the type has none.
    pub fn intern_vtable(
        &mut self,
        key: &str,
        type_id: u32,
        type_name: &str,
        header_symbols: &[String],
        method_symbols: &[String],
    ) -> Result<DataId, CodegenError> {
        if let Some(id) = self.vtables.get(key) {
            return Ok(*id);
        }
        let ptr_bytes = self.pointer_type().bytes() as usize;
        let name = format!("__raven_vtable_{}", self.vtable_counter);
        self.vtable_counter += 1;
        let data_id = self
            .module
            .declare_data(&name, Linkage::Local, false, false)?;
        let repr = self.intern_static_string(format!("<{type_name} object>").as_bytes())?;

        let mut desc = DataDescription::new();
        // Zeroed pointer slots; the type id is written in place and every
        // other filled slot is an address relocation.
        let first_method = crate::mir::DYN_METHODS_START;
        let total = ptr_bytes * (first_method + method_symbols.len());
        let mut bytes = vec![0u8; total];
        bytes[..ptr_bytes].copy_from_slice(&(type_id as u64).to_le_bytes()[..ptr_bytes]);
        desc.define(bytes.into_boxed_slice());
        desc.set_align(8);
        let repr_gv = self.module.declare_data_in_data(repr, &mut desc);
        desc.write_data_addr(ptr_bytes as u32, repr_gv, 0);
        // A header method is used only with the header's shape: `equals`
        // takes the receiver and one value, `to_string` and `hash` only the
        // receiver. A same-named method of another shape keeps the default.
        for (i, sym) in header_symbols.iter().enumerate() {
            let arity = if crate::mir::DYN_HEADER[i] == "equals" {
                2
            } else {
                1
            };
            let fits = |id: FuncId| {
                self.module
                    .declarations()
                    .get_function_decl(id)
                    .signature
                    .params
                    .len()
                    == arity
            };
            if let Some(func_id) = self.function_id(sym).filter(|id| fits(*id)) {
                let func_ref = self.module.declare_func_in_data(func_id, &mut desc);
                desc.write_function_addr(((2 + i) * ptr_bytes) as u32, func_ref);
            }
        }
        for (i, sym) in method_symbols.iter().enumerate() {
            let i = first_method + i;
            let func_id = self.function_id(sym).ok_or_else(|| {
                CodegenError::Unsupported(format!(
                    "vtable slot {} references undefined method symbol `{}`",
                    i, sym
                ))
            })?;
            let func_ref = self.module.declare_func_in_data(func_id, &mut desc);
            desc.write_function_addr((i * ptr_bytes) as u32, func_ref);
        }
        self.module.define_data(data_id, &desc)?;
        self.vtables.insert(key.to_string(), data_id);
        Ok(data_id)
    }

    /// Emit the read-only data for one type's reflection metadata and
    /// return the descriptor the main shim needs to call `raven_type_register`.
    /// The type id matches the GC descriptor id (interned by mangle), so a
    /// boxed value's runtime id and its metadata always agree. See
    /// `docs/guide/language-reference.md`.
    fn intern_reflect_metadata(
        &mut self,
        mangle: &str,
        info: &crate::mir::ReflectType,
    ) -> Result<ReflectRegistration, CodegenError> {
        let type_id = self.intern_descriptor(mangle, 0);
        let name_id = self.intern_cstring(info.name.as_bytes())?;

        // Resolve each field's type id (by mangle) and intern its name.
        let field_count = info.fields.len();
        let mut field_name_ids = Vec::with_capacity(field_count);
        let mut field_type_ids = Vec::with_capacity(field_count);
        let mut field_gc = Vec::with_capacity(field_count);
        for f in &info.fields {
            field_name_ids.push(self.intern_cstring(f.name.as_bytes())?);
            field_type_ids.push(self.intern_descriptor(&f.type_mangle, 0));
            field_gc.push(if f.is_gc_ptr { 1u32 } else { 0u32 });
        }

        let ptr_bytes = self.pointer_type().bytes() as usize;
        // An array of pointers to the field-name C strings, filled by a data
        // relocation per slot.
        let names_arr = if field_count == 0 {
            None
        } else {
            let n = format!("__raven_reflect_names_{}", self.reflect_counter);
            self.reflect_counter += 1;
            let id = self.module.declare_data(&n, Linkage::Local, false, false)?;
            let mut desc = DataDescription::new();
            desc.set_align(8);
            desc.define(vec![0u8; ptr_bytes * field_count].into_boxed_slice());
            for (i, name_id) in field_name_ids.iter().enumerate() {
                let gv = self.module.declare_data_in_data(*name_id, &mut desc);
                desc.write_data_addr((i * ptr_bytes) as u32, gv, 0);
            }
            self.module.define_data(id, &desc)?;
            Some(id)
        };

        // An array of u32 field type ids, and an array of u32 gc flags.
        let type_ids_arr = self.intern_u32_array(&field_type_ids)?;
        let gc_arr = self.intern_u32_array(&field_gc)?;

        Ok(ReflectRegistration {
            type_id,
            name_id,
            is_struct: info.is_struct,
            field_count: field_count as u32,
            names_arr,
            type_ids_arr,
            gc_arr,
        })
    }

    /// Intern a `u32` array as a read-only data symbol, or `None` when
    /// empty. Little-endian, matching the target ABIs Raven supports.
    fn intern_u32_array(&mut self, values: &[u32]) -> Result<Option<DataId>, CodegenError> {
        if values.is_empty() {
            return Ok(None);
        }
        let n = format!("__raven_reflect_u32_{}", self.reflect_counter);
        self.reflect_counter += 1;
        let id = self.module.declare_data(&n, Linkage::Local, false, false)?;
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for v in values {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut desc = DataDescription::new();
        desc.set_align(4);
        desc.define(bytes.into_boxed_slice());
        self.module.define_data(id, &desc)?;
        Ok(Some(id))
    }

    /// Return the descriptor id for an aggregate type, assigning a fresh
    /// id and recording its GC pointer mask the first time the type is
    /// seen. `name` is a stable per-type key (the mangled type name);
    /// `mask` is the same for every occurrence of a given type, so a
    /// later call with the same name keeps the first id.
    pub fn intern_descriptor(&mut self, name: &str, mask: u64) -> u32 {
        if let Some(d) = self.descriptors.get(name) {
            return d.type_id;
        }
        let type_id = self.next_type_id;
        self.next_type_id += 1;
        self.descriptors.insert(
            name.to_string(),
            StructDescriptor {
                type_id,
                ptr_mask: mask,
            },
        );
        type_id
    }

    /// Like `intern_descriptor`, but unions `mask` into an existing
    /// descriptor rather than keeping the first one. Used for enum types,
    /// whose variants are constructed independently: a value's traced
    /// pointer slots are the union of every variant's payload pointers,
    /// so the collector traces the active variant's pointers whichever
    /// it is. (A variant only ever populates its own payload slots; the
    /// inactive slots are zero and trace harmlessly.)
    pub fn merge_descriptor(&mut self, name: &str, mask: u64) -> u32 {
        if let Some(d) = self.descriptors.get_mut(name) {
            d.ptr_mask |= mask;
            return d.type_id;
        }
        let type_id = self.next_type_id;
        self.next_type_id += 1;
        self.descriptors.insert(
            name.to_string(),
            StructDescriptor {
                type_id,
                ptr_mask: mask,
            },
        );
        type_id
    }

    /// Record the GC pointer mask of one enum variant under its enum type id, so
    /// the entry shim can register it with the collector for discriminant-aware
    /// tracing. Idempotent: the back end always passes the same mask for a given
    /// `(type_id, variant)`.
    pub fn record_enum_variant(&mut self, type_id: u32, variant: u32, mask: u64) {
        self.enum_variants
            .entry(type_id)
            .or_default()
            .insert(variant, mask);
    }

    /// Union the pointer bits for slots past 63 into the wide descriptor of
    /// `(type_id, variant)`. A no-op for a type of 64 slots or fewer.
    pub fn merge_wide(&mut self, type_id: u32, variant: u32, words: &[u64]) {
        if words.is_empty() {
            return;
        }
        let entry = self.wide_masks.entry((type_id, variant)).or_default();
        if entry.len() < words.len() {
            entry.resize(words.len(), 0);
        }
        for (e, w) in entry.iter_mut().zip(words) {
            *e |= w;
        }
    }

    /// Borrow the underlying Cranelift module for low level operations.
    pub fn module(&mut self) -> &mut dyn Module {
        &mut *self.module
    }

    /// Whether this program is compiled in memory for the REPL.
    pub fn is_jit(&self) -> bool {
        self.jit.is_some()
    }

    /// Look up the Cranelift function id for a previously declared MIR
    /// function by its mangled name.
    pub fn function_id(&self, mangled: &str) -> Option<FuncId> {
        self.functions.get(mangled).copied()
    }

    /// Look up the Cranelift function id for a runtime intrinsic by
    /// its C symbol name.
    pub fn runtime_id(&self, symbol: &str) -> Option<FuncId> {
        self.runtime.get(symbol).copied()
    }

    /// Width of an integer wide enough to hold a pointer on the host
    /// target.
    pub fn pointer_type(&self) -> cranelift_codegen::ir::Type {
        self.module.target_config().pointer_type()
    }

    /// The target's default calling convention (the platform C ABI). Used to
    /// classify how a `@repr(C)` struct crosses the FFI by value.
    pub fn default_call_conv(&self) -> CallConv {
        self.module.target_config().default_call_conv
    }

    /// Intern a byte slice as a static data symbol and return its id.
    ///
    /// Identical byte sequences share a single symbol so that repeated
    /// literals do not bloat the object file.
    pub fn intern_string(&mut self, bytes: &[u8]) -> Result<DataId, CodegenError> {
        if let Some(id) = self.strings.get(bytes) {
            return Ok(*id);
        }
        let name = format!("__raven_str_{}", self.string_counter);
        self.string_counter += 1;
        let id = self
            .module
            .declare_data(&name, Linkage::Local, false, false)?;
        let mut desc = DataDescription::new();
        desc.define(bytes.to_vec().into_boxed_slice());
        self.module.define_data(id, &desc)?;
        self.strings.insert(bytes.to_vec(), id);
        Ok(id)
    }

    /// A string literal as a prebuilt `String` object in writable data, so
    /// using it allocates nothing. Strings are immutable, the collector only
    /// sweeps its own heap pages, and marking just stamps the header, so a
    /// static object is safe to hand out as an ordinary GC pointer.
    pub fn intern_static_string(&mut self, bytes: &[u8]) -> Result<DataId, CodegenError> {
        if let Some(id) = self.static_strings.get(bytes) {
            return Ok(*id);
        }
        let text = self.intern_string(bytes)?;
        let name = format!("__raven_strobj_{}", self.static_strings.len());
        let id = self
            .module
            .declare_data(&name, Linkage::Local, true, false)?;
        let len = u32::try_from(bytes.len()).map_err(|_| {
            CodegenError::Unsupported("string literal longer than 4 GiB".to_string())
        })?;
        let mut object = Vec::with_capacity(24);
        object.extend_from_slice(&STATIC_STRING_TAG.to_le_bytes());
        object.extend_from_slice(&0u32.to_le_bytes());
        // `cap` carries the runtime's ASCII bit, so indexing an ASCII literal
        // never scans it.
        let cap = if bytes.is_ascii() {
            len | STATIC_STRING_ASCII
        } else {
            len
        };
        object.extend_from_slice(&len.to_le_bytes());
        object.extend_from_slice(&cap.to_le_bytes());
        object.extend_from_slice(&0u64.to_le_bytes());
        let mut desc = DataDescription::new();
        desc.define(object.into_boxed_slice());
        desc.set_align(8);
        let gv = self.module.declare_data_in_data(text, &mut desc);
        desc.write_data_addr(16, gv, 0);
        self.module.define_data(id, &desc)?;
        self.static_strings.insert(bytes.to_vec(), id);
        Ok(id)
    }

    /// Intern a C string literal as a static, read-only,
    /// null-terminated byte buffer and return its data id.
    ///
    /// The literal's bytes are stored verbatim with a trailing `\0`
    /// appended, matching the `*const c_char` a C function expects.
    /// Identical literals (after null termination) share one symbol.
    /// The interning table is keyed by the null-terminated bytes, which
    /// never collides with a plain string literal of the same text
    /// because that literal interns its bytes without the terminator.
    pub fn intern_cstring(&mut self, text: &[u8]) -> Result<DataId, CodegenError> {
        let mut bytes = text.to_vec();
        bytes.push(0);
        if let Some(id) = self.strings.get(&bytes) {
            return Ok(*id);
        }
        let name = format!("__raven_cstr_{}", self.string_counter);
        self.string_counter += 1;
        let id = self
            .module
            .declare_data(&name, Linkage::Local, false, false)?;
        let mut desc = DataDescription::new();
        desc.define(bytes.clone().into_boxed_slice());
        self.module.define_data(id, &desc)?;
        self.strings.insert(bytes, id);
        Ok(id)
    }

    /// Declare the runtime C ABI symbols the backend can call into.
    ///
    /// The heap-value lowering needs the string and integer print
    /// helpers, the struct value constructor and accessor, the GC root
    /// frame and struct descriptor registration entry points, and the
    /// closure constructor and accessors. They are all declared up front
    /// so any function body can reference them.
    pub fn declare_runtime_imports(&mut self) -> Result<(), CodegenError> {
        let ptr = self.pointer_type();
        let i32t = types::I32;
        let i64t = types::I64;

        // raven_println_str(ptr, len)
        let mut sig = self.make_sig(&[ptr, ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_PRINTLN_STR, &sig)?;

        // raven_print_str(ptr, len)
        sig = self.make_sig(&[ptr, ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_PRINT_STR, &sig)?;

        // raven_float_mod(a: f64, b: f64) -> f64
        sig = self.make_sig(&[types::F64, types::F64], &[types::F64]);
        self.declare_runtime(intrinsics::RUNTIME_FLOAT_MOD, &sig)?;

        sig = self.make_sig(&[types::F64, types::F64], &[types::F64]);
        self.declare_runtime(intrinsics::RUNTIME_FLOAT_FLOORDIV, &sig)?;

        // raven_read_line() -> String ptr
        sig = self.make_sig(&[], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_READ_LINE, &sig)?;

        // raven_struct_new(field_count: u32, type_id: u32) -> ptr
        sig = self.make_sig(&[i32t, i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRUCT_NEW, &sig)?;

        // raven_struct_fields(ptr) -> ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRUCT_FIELDS, &sig)?;

        // raven_struct_register(type_id: u32, ptr_mask: u64)
        sig = self.make_sig(&[i32t, i64t], &[]);
        self.declare_runtime(intrinsics::RUNTIME_STRUCT_REGISTER, &sig)?;

        // raven_enum_register(type_id: u32, variant: u32, ptr_mask: u64)
        sig = self.make_sig(&[i32t, i32t, i64t], &[]);
        self.declare_runtime(intrinsics::RUNTIME_ENUM_REGISTER, &sig)?;

        // raven_gc_register_wide(type_id: u32, variant: u32, word: u32, bits: u64)
        sig = self.make_sig(&[i32t, i32t, i32t, i64t], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GC_REGISTER_WIDE, &sig)?;

        // raven_gc_set_chain_accessor(f: ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GC_SET_CHAIN_ACCESSOR, &sig)?;

        // raven_gc_push_root(slot: ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GC_PUSH_ROOT, &sig)?;

        // raven_gc_pop_roots(n: usize)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GC_POP_ROOTS, &sig)?;

        // raven_gc_enter_running() / raven_gc_exit_running() / raven_gc_safepoint()
        sig = self.make_sig(&[], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GC_ENTER_RUNNING, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_EXIT_RUNNING, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_SAFEPOINT, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_ENABLE_YOUNG, &sig)?;
        self.define_safepoint_thunk()?;

        // raven_defer_enter_frame()
        sig = self.make_sig(&[], &[]);
        self.declare_runtime(intrinsics::RUNTIME_DEFER_ENTER_FRAME, &sig)?;

        // raven_defer_run_frame()
        sig = self.make_sig(&[], &[]);
        self.declare_runtime(intrinsics::RUNTIME_DEFER_RUN_FRAME, &sig)?;

        // raven_defer_push(closure ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_DEFER_PUSH, &sig)?;

        // raven_go_spawn(closure ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_GO_SPAWN, &sig)?;

        // raven_list_new(element_size: u32, element_align: u32, cap: u32,
        //                elements_are_gc_ptrs: u32) -> List ptr
        sig = self.make_sig(&[i32t, i32t, i32t, i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_NEW, &sig)?;

        // raven_list_len(List ptr) -> u32
        sig = self.make_sig(&[ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_LEN, &sig)?;

        // raven_list_elements(List ptr) -> byte ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_ELEMENTS, &sig)?;

        // raven_list_push(List ptr, payload ptr)
        sig = self.make_sig(&[ptr, ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_PUSH, &sig)?;

        // raven_list_reserve(List ptr, additional: i64)
        sig = self.make_sig(&[ptr, types::I64], &[]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_RESERVE, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_LIST_REPEAT_LAST, &sig)?;

        // raven_list_pop(List ptr, out ptr) -> u32
        sig = self.make_sig(&[ptr, ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_POP, &sig)?;

        // raven_list_get(List ptr, index: u32, out ptr) -> u32
        sig = self.make_sig(&[ptr, i32t, ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_LIST_GET, &sig)?;

        // raven_panic_at(msg ptr, len: usize, loc: u32) -> ! (no Cranelift return)
        sig = self.make_sig(&[ptr, ptr, i32t], &[]);
        self.declare_runtime(intrinsics::RUNTIME_PANIC_AT, &sig)?;

        // raven_debug_register(table ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_DEBUG_REGISTER, &sig)?;

        // raven_closure_new(fn_ptr, size: u32, align: u32, count: u32,
        //                   ptr_count: u32) -> ptr
        sig = self.make_sig(&[ptr, i32t, i32t, i32t, i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_CLOSURE_NEW, &sig)?;

        // raven_closure_fn_ptr(ptr) -> ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_CLOSURE_FN_PTR, &sig)?;

        // raven_closure_captures(ptr) -> ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_CLOSURE_CAPTURES, &sig)?;

        // String value support for interpolation and the generalized
        // print path.
        let f64t = types::F64;

        // raven_string_from_bytes(ptr, len) -> String ptr
        sig = self.make_sig(&[ptr, ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_FROM_BYTES, &sig)?;

        // raven_string_bytes(String ptr) -> byte ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_BYTES, &sig)?;

        // raven_string_len(String ptr) -> u32
        sig = self.make_sig(&[ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_LEN, &sig)?;

        // raven_string_byte_at(String ptr, index: usize) -> i32
        sig = self.make_sig(&[ptr, ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_BYTE_AT, &sig)?;

        // raven_string_substring(String ptr, start: usize, end: usize)
        //   -> String ptr
        sig = self.make_sig(&[ptr, ptr, ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_SUBSTRING, &sig)?;

        // raven_string_from_byte(byte: i32) -> String ptr
        sig = self.make_sig(&[i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_FROM_BYTE, &sig)?;

        // raven_string_concat(String ptr, String ptr) -> String ptr
        sig = self.make_sig(&[ptr, ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_CONCAT, &sig)?;
        for (i, name) in intrinsics::RUNTIME_STRING_CONCAT_N.iter().enumerate() {
            sig = self.make_sig(&vec![ptr; i + 3], &[ptr]);
            self.declare_runtime(name, &sig)?;
        }

        // raven_string_eq(String ptr, String ptr) -> i8 (Bool)
        sig = self.make_sig(&[ptr, ptr], &[types::I8]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_EQ, &sig)?;

        // raven_string_cmp(String ptr, String ptr) -> i64 (Int: -1/0/1)
        sig = self.make_sig(&[ptr, ptr], &[i64t]);
        self.declare_runtime(intrinsics::RUNTIME_STRING_CMP, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_STRING_MATCH, &sig)?;

        // raven_int_to_string(i64) -> String ptr
        sig = self.make_sig(&[i64t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_INT_TO_STRING, &sig)?;

        // raven_bool_to_string(i8) -> String ptr
        sig = self.make_sig(&[types::I8], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_BOOL_TO_STRING, &sig)?;

        // raven_float_to_string(f64) -> String ptr
        sig = self.make_sig(&[f64t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_FLOAT_TO_STRING, &sig)?;

        // raven_char_to_string(u32) -> String ptr
        sig = self.make_sig(&[i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_CHAR_TO_STRING, &sig)?;

        // raven_ffi_alloc(bytes: usize) -> ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_FFI_ALLOC, &sig)?;

        // raven_ffi_free(p: ptr)
        sig = self.make_sig(&[ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_FFI_FREE, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_KEEP, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_RELEASE, &sig)?;
        self.declare_runtime(intrinsics::RUNTIME_GC_REMEMBER, &sig)?;

        // Runtime reflection. See `docs/guide/language-reference.md`.
        // raven_type_register(type_id: u32, name: ptr, is_struct: u32,
        //   field_count: u32, field_names: ptr, field_type_ids: ptr,
        //   field_is_gc_ptr: ptr)
        sig = self.make_sig(&[i32t, ptr, i32t, i32t, ptr, ptr, ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_TYPE_REGISTER, &sig)?;

        // raven_any_new(value: u64, type_id: u32, is_gc_ptr: u32) -> Any ptr
        sig = self.make_sig(&[i64t, i32t, i32t], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_NEW, &sig)?;

        // raven_any_type_id(Any ptr) -> u32
        sig = self.make_sig(&[ptr], &[i32t]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_TYPE_ID, &sig)?;

        // raven_any_payload(Any ptr) -> u64
        sig = self.make_sig(&[ptr], &[i64t]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_PAYLOAD, &sig)?;

        // raven_any_type_name(Any ptr) -> String ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_TYPE_NAME, &sig)?;

        // raven_any_field_names(Any ptr) -> List ptr
        sig = self.make_sig(&[ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_FIELD_NAMES, &sig)?;

        // raven_any_get_field(Any ptr, name String ptr) -> Any ptr
        sig = self.make_sig(&[ptr, ptr], &[ptr]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_GET_FIELD, &sig)?;

        // raven_any_set_field(Any ptr, name String ptr, value Any ptr)
        sig = self.make_sig(&[ptr, ptr, ptr], &[]);
        self.declare_runtime(intrinsics::RUNTIME_ANY_SET_FIELD, &sig)?;

        Ok(())
    }

    /// Build a Cranelift signature from parameter and return types under
    /// the module's default calling convention.
    fn make_sig(
        &self,
        params: &[cranelift_codegen::ir::Type],
        returns: &[cranelift_codegen::ir::Type],
    ) -> Signature {
        let mut s = self.module.make_signature();
        for p in params {
            s.params.push(AbiParam::new(*p));
        }
        for r in returns {
            s.returns.push(AbiParam::new(*r));
        }
        s
    }

    /// Declare one imported runtime symbol and record its id.
    fn declare_runtime(
        &mut self,
        symbol: &'static str,
        sig: &Signature,
    ) -> Result<(), CodegenError> {
        let id = self.module.declare_function(symbol, Linkage::Import, sig)?;
        self.runtime.insert(symbol, id);
        Ok(())
    }

    /// Declare every foreign function from the program's `extern`
    /// blocks as an imported C-ABI symbol.
    ///
    /// The signature uses each parameter's and the return's C ABI
    /// machine type (`CInt` -> i32, pointers -> pointer width) under the
    /// module's default calling convention, which is the platform C ABI.
    /// The symbol is recorded in the function table under its raw C name
    /// so a `Call` to that name resolves to the import; the linker
    /// satisfies it from the CRT (for `strlen`, `abs`, ...) or a library
    /// supplied on the link line. See `docs/specs/ffi.md`.
    pub fn declare_externs(&mut self, program: &MirProgram) -> Result<(), CodegenError> {
        let ptr = self.pointer_type();
        // Only declare a foreign function the program actually references.
        // Declaring an `extern "C"` symbol as an import still emits an
        // undefined external that the linker must resolve, so an `extern`
        // block whose function is never called or address-taken would fail
        // the link with an unresolved-symbol error.
        let referenced = Self::referenced_symbols(program);
        for ext in &program.externs {
            if self.functions.contains_key(&ext.name) {
                continue;
            }
            if !referenced.contains(ext.name.as_str()) {
                continue;
            }
            let conv = self.module.target_config().default_call_conv;
            let mut sig = self.module.make_signature();
            // A by-value struct return that does not fit in registers comes
            // back through a hidden first pointer (sret): Windows x64 and
            // AArch64 for >16 bytes, System V for the MEMORY class.
            let ret_plan = self.repr_c_plan(&ext.ret, conv);
            if matches!(
                ret_plan,
                Some(super::function::RegPlan::ByRef) | Some(super::function::RegPlan::Memory(_))
            ) {
                sig.params
                    .push(AbiParam::special(ptr, ArgumentPurpose::StructReturn));
            }
            for p in &ext.params {
                Self::push_abi(&mut sig.params, self.repr_c_plan(p, conv), p, ptr, true);
            }
            Self::push_abi(&mut sig.returns, ret_plan, &ext.ret, ptr, false);
            let id = self
                .module
                .declare_function(&ext.name, Linkage::Import, &sig)?;
            self.functions.insert(ext.name.clone(), id);
            self.extern_params
                .insert(ext.name.clone(), ext.params.clone());
            self.extern_rets.insert(ext.name.clone(), ext.ret.clone());
            if ext.variadic {
                self.variadic_externs.insert(ext.name.clone());
            }
        }
        Ok(())
    }

    /// The set of symbol names the program references directly: every call
    /// target and every function whose address is taken. An `extern` symbol
    /// outside this set is never used and need not be declared (and so linked).
    fn referenced_symbols(program: &MirProgram) -> std::collections::HashSet<&str> {
        use crate::mir::ir::{MirRvalue, MirStatement};
        let mut set: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for func in &program.functions {
            for block in &func.blocks {
                for stmt in &block.statements {
                    if let MirStatement::Assign { rvalue, .. } = stmt {
                        match rvalue {
                            MirRvalue::Call { callee, .. } => {
                                set.insert(callee.mangled.as_str());
                            }
                            MirRvalue::FnAddr { mangled } => {
                                set.insert(mangled.as_str());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        set
    }

    /// The by-value register plan for a MIR type, or `None` when it is not a
    /// recorded `@repr(C)` struct.
    fn repr_c_plan(&self, ty: &MirType, conv: CallConv) -> Option<super::function::RegPlan> {
        if !matches!(ty, MirType::Struct { .. }) {
            return None;
        }
        let layout = self.repr_c_layout(&ty.mangle())?;
        Some(super::function::repr_c_register_plan(layout, conv))
    }

    /// Push the C ABI parameter or return value(s) for `ty` onto `out`: a
    /// by-value struct expands to its register slots' types, a single pointer
    /// (by reference), or a stack-passed aggregate (`StructArgument`, the
    /// System V MEMORY class, parameters only); a scalar uses its C machine
    /// type. A struct returned through the `sret` pointer adds no return.
    fn push_abi(
        out: &mut Vec<AbiParam>,
        plan: Option<super::function::RegPlan>,
        ty: &MirType,
        ptr: Type,
        is_param: bool,
    ) {
        use super::function::RegPlan;
        match plan {
            // A struct returned through the sret pointer has no return value:
            // Cranelift hands the pointer back itself.
            Some(RegPlan::ByRef | RegPlan::Memory(_)) if !is_param => {}
            Some(RegPlan::ByRef) => out.push(AbiParam::new(ptr)),
            Some(RegPlan::Memory(size)) => out.push(AbiParam::special(
                ptr,
                ArgumentPurpose::StructArgument(size),
            )),
            Some(RegPlan::Regs(slots)) => {
                for s in slots {
                    out.push(AbiParam::new(s.ty));
                }
            }
            None => {
                if let Some(t) = super::function::cranelift_ty(ty, ptr) {
                    out.push(AbiParam::new(t));
                }
            }
        }
    }

    /// Parameter types of a declared extern C function, if `name` names
    /// one. Used by a call site to coerce arguments to the C ABI width.
    pub fn extern_params(&self, name: &str) -> Option<&[MirType]> {
        self.extern_params.get(name).map(|v| v.as_slice())
    }

    /// True when `name` is a variadic extern C function, so a call dispatches
    /// through `call_indirect` with a per-call signature.
    pub fn extern_is_variadic(&self, name: &str) -> bool {
        self.variadic_externs.contains(name)
    }

    /// Return type of a declared extern C function, if `name` names one.
    /// Used by a call site to marshal a by-value struct return.
    pub fn extern_ret(&self, name: &str) -> Option<&MirType> {
        self.extern_rets.get(name)
    }

    /// Parameter types of a declared Raven function, if `name` names one.
    /// Used by a call site to coerce arguments to the callee's parameter
    /// machine width.
    pub fn fn_params(&self, name: &str) -> Option<&[MirType]> {
        self.fn_params.get(name).map(|v| v.as_slice())
    }

    /// Declare every MIR function ahead of body emission so that calls
    /// between functions can be resolved without a fix up pass.
    ///
    /// The Raven `main` is declared under an internal symbol and wrapped
    /// by an exported `int main(void)` shim. The shim is what the C
    /// runtime starts; it calls the Raven body and returns `0`, so the
    /// process exit code is deterministic rather than whatever the
    /// runtime reads out of a register after a unit returning function.
    pub fn declare_functions(&mut self, program: &MirProgram) -> Result<(), CodegenError> {
        for func in &program.functions {
            let sig = self.signature_for(func)?;
            let is_main = if self.jit.is_some() {
                func.origin == crate::hir::REPL_ENTRY_FN
            } else {
                func.origin == "main"
            };
            let linkage = Linkage::Local;
            let name = if is_main {
                RAVEN_MAIN_SYMBOL.to_string()
            } else {
                func.name.clone()
            };
            let id = self.module.declare_function(&name, linkage, &sig)?;
            self.functions.insert(func.name.clone(), id);
            let param_tys: Vec<MirType> = func
                .params
                .iter()
                .map(|p| func.local_decl(*p).ty.clone())
                .collect();
            self.fn_params.insert(func.name.clone(), param_tys);
            if is_main {
                let shim = self.declare_main_shim()?;
                self.main_entry = Some(MainEntry {
                    shim,
                    raven_main: id,
                });
            }
        }
        Ok(())
    }

    /// Declare the exported `int main(void)` C entry shim.
    fn declare_main_shim(&mut self) -> Result<FuncId, CodegenError> {
        let mut sig = Signature::new(self.module.target_config().default_call_conv);
        sig.returns.push(AbiParam::new(types::I32));
        let name = if self.jit.is_some() {
            "__raven_jit_main"
        } else {
            "main"
        };
        let id = self.module.declare_function(name, Linkage::Export, &sig)?;
        Ok(id)
    }

    /// Lower the body of every declared MIR function.
    pub fn define_functions(&mut self, program: &MirProgram) -> Result<(), CodegenError> {
        let mut built = Vec::with_capacity(program.functions.len());
        for func in &program.functions {
            self.cur_loc = NO_LOC;
            built.push(self.build_one(func)?);
        }
        // Build the IR in order (it declares symbols in the module), compile
        // the functions on every core, then define them in order.
        let isa = self.module.isa();
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(built.len().max(1));
        let chunk = built.len().div_ceil(threads).max(1);
        let errors: Vec<Option<String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = built
                .chunks_mut(chunk)
                .map(|part| {
                    // Cranelift recurses over deep expression trees; give
                    // these workers the same headroom as the main compiler
                    // thread instead of the 2 MB default.
                    std::thread::Builder::new()
                        .stack_size(256 * 1024 * 1024)
                        .spawn_scoped(scope, move || {
                            for (_, ctx, name) in part.iter_mut() {
                                let mut plane = cranelift_codegen::control::ControlPlane::default();
                                if let Err(e) = ctx.compile(isa, &mut plane) {
                                    return Some(format!(
                                        "define {}: Compilation error: {}",
                                        name, e.inner
                                    ));
                                }
                            }
                            None
                        })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| match h {
                    Ok(h) => h
                        .join()
                        .unwrap_or_else(|_| Some("codegen thread panicked".into())),
                    Err(e) => Some(format!("could not start a codegen thread: {e}")),
                })
                .collect()
        });
        if let Some(msg) = errors.into_iter().flatten().next() {
            return Err(CodegenError::Codegen(msg));
        }
        for ((func_id, ctx, name), func) in built.iter().zip(&program.functions) {
            let compiled = ctx.compiled_code().expect("compiled above");
            // Runs of (start offset, location id); code outside any
            // Cranelift range maps to NO_LOC.
            let mut runs: Vec<(u32, u32)> = Vec::new();
            let mut end = 0;
            for r in compiled.buffer.get_srclocs_sorted() {
                let loc = if r.loc.is_abs() {
                    r.loc.as_abs()
                } else {
                    r.loc.relocate(ctx.func.params.base_srcloc())
                };
                let loc = if loc.is_default() { NO_LOC } else { loc.bits() };
                if r.start > end {
                    push_run(&mut runs, end, NO_LOC);
                }
                push_run(&mut runs, r.start, loc);
                end = r.end;
            }
            push_run(&mut runs, end, NO_LOC);
            self.debug_funcs.push((
                *func_id,
                func.origin.clone(),
                compiled.code_buffer().len() as u32,
                runs,
            ));
            self.module
                .define_function_bytes(
                    *func_id,
                    compiled.buffer.min_alignment as u64,
                    compiled.code_buffer(),
                    &compiled
                        .buffer
                        .relocs()
                        .iter()
                        .map(|r| {
                            cranelift_module::ModuleReloc::from_mach_reloc(r, &ctx.func, *func_id)
                        })
                        .collect::<Vec<_>>(),
                )
                .map_err(|e| CodegenError::Codegen(format!("define {}: {}", name, e)))?;
        }
        if self.main_entry.is_some() {
            self.define_main_shim(program)?;
        }
        Ok(())
    }

    /// Emit the table `raven_panic_at` reads to name functions and lines.
    /// The layout is documented in the runtime's `debug.rs`.
    fn define_debug_table(&mut self) -> Result<DataId, CodegenError> {
        let cwd: Vec<PathBuf> = std::env::current_dir()
            .into_iter()
            .flat_map(|d| [d.canonicalize().ok(), Some(d)])
            .flatten()
            .collect();
        let mut strings: Vec<u8> = Vec::new();
        let mut seen: HashMap<String, (u32, u32)> = HashMap::new();
        let mut intern = |s: String| -> (u32, u32) {
            *seen.entry(s).or_insert_with_key(|s| {
                let at = (strings.len() as u32, s.len() as u32);
                strings.extend_from_slice(s.as_bytes());
                at
            })
        };
        let n_funcs = self.debug_funcs.len();
        let n_ranges: usize = self.debug_funcs.iter().map(|f| f.3.len()).sum();
        let ranges_off = 40 + 32 * n_funcs;
        let locs_off = ranges_off + 8 * n_ranges;
        let strings_off = locs_off + 24 * self.locs.len();
        let mut bytes = vec![0u8; strings_off];
        let put32 =
            |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let put64 =
            |b: &mut [u8], at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        put64(&mut bytes, 0, n_funcs as u64);
        put64(&mut bytes, 8, self.locs.len() as u64);
        put64(&mut bytes, 16, ranges_off as u64);
        put64(&mut bytes, 24, locs_off as u64);
        put64(&mut bytes, 32, strings_off as u64);
        let mut range = 0;
        for (i, (_, name, size, runs)) in self.debug_funcs.iter().enumerate() {
            let f = 40 + 32 * i;
            let (name_off, name_len) = intern(name.clone());
            put32(&mut bytes, f + 8, *size);
            put32(&mut bytes, f + 12, range as u32);
            put32(&mut bytes, f + 16, runs.len() as u32);
            put32(&mut bytes, f + 20, name_off);
            put32(&mut bytes, f + 24, name_len);
            for &(start, loc) in runs {
                let r = ranges_off + 8 * range;
                put32(&mut bytes, r, start);
                put32(&mut bytes, r + 4, loc);
                range += 1;
            }
        }
        for (i, (file, line, func)) in self.locs.iter().enumerate() {
            let (off, len) = intern(display_path(file, &cwd));
            let (func_off, func_len) = intern(func.to_string());
            let l = locs_off + 24 * i;
            put32(&mut bytes, l, off);
            put32(&mut bytes, l + 4, len);
            put32(&mut bytes, l + 8, *line);
            put32(&mut bytes, l + 12, func_off);
            put32(&mut bytes, l + 16, func_len);
        }
        bytes.extend_from_slice(&strings);

        let mut desc = DataDescription::new();
        desc.define(bytes.into_boxed_slice());
        desc.set_align(8);
        for (i, (func_id, ..)) in self.debug_funcs.iter().enumerate() {
            let fref = self.module.declare_func_in_data(*func_id, &mut desc);
            desc.write_function_addr(40 + 32 * i as u32, fref);
        }
        let id = self
            .module
            .declare_data("__raven_debug_table", Linkage::Local, false, false)?;
        self.module.define_data(id, &desc)?;
        Ok(id)
    }

    /// Emit the body of the `int main(void)` shim: register every type's GC
    /// descriptor and reflection metadata, then call the Raven `main`,
    /// discard its result, and return `0`.
    fn define_main_shim(&mut self, program: &MirProgram) -> Result<(), CodegenError> {
        let MainEntry { shim, raven_main } = self
            .main_entry
            .as_ref()
            .expect("define_main_shim called without a declared main");
        let shim = *shim;
        let raven_main = *raven_main;

        // Intern reflection metadata first: interning a field's or a boxed
        // type's id may mint a fresh descriptor, so this must run before the
        // descriptor snapshot below so every new id is also GC-registered.
        // Order by mangle for deterministic output.
        let mut reflect_keys: Vec<&String> = program.reflect_types.keys().collect();
        reflect_keys.sort();
        let mut registrations = Vec::with_capacity(reflect_keys.len());
        for key in reflect_keys {
            let info = &program.reflect_types[key];
            registrations.push(self.intern_reflect_metadata(key, info)?);
        }

        let mut ctx = Context::new();
        ctx.func.signature = {
            let mut sig = Signature::new(self.module.target_config().default_call_conv);
            sig.returns.push(AbiParam::new(types::I32));
            sig
        };

        let callee = self.module.declare_func_in_func(raven_main, &mut ctx.func);
        let debug_table = self.define_debug_table()?;
        let debug_table = self.module.declare_data_in_func(debug_table, &mut ctx.func);
        let debug_register = self
            .runtime_id(intrinsics::RUNTIME_DEBUG_REGISTER)
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let accessor = self.chain_accessor()?;
        let accessor_ref = self.module.declare_func_in_func(accessor, &mut ctx.func);
        let set_accessor_ref = self
            .runtime_id(intrinsics::RUNTIME_GC_SET_CHAIN_ACCESSOR)
            .filter(|_| self.jit.is_none())
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let ptr_ty = self.module.target_config().pointer_type();
        // Collect descriptors and the registration symbol before the
        // builder borrows the function, so the closure below only needs
        // the resolved references.
        let descriptors: Vec<StructDescriptor> = self.descriptors.values().copied().collect();
        // Flatten the enum variant masks into (type_id, variant, mask) triples
        // for the entry shim to register.
        let enum_regs: Vec<(u32, u32, u64)> = self
            .enum_variants
            .iter()
            .flat_map(|(&tid, variants)| variants.iter().map(move |(&v, &m)| (tid, v, m)))
            .collect();
        let register_id = self.runtime_id(intrinsics::RUNTIME_STRUCT_REGISTER);
        let register_ref =
            register_id.map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let wide_regs: Vec<(u32, u32, u32, u64)> = self
            .wide_masks
            .iter()
            .flat_map(|(&(tid, variant), words)| {
                words
                    .iter()
                    .enumerate()
                    .filter(|(_, &bits)| bits != 0)
                    .map(move |(w, &bits)| (tid, variant, w as u32 + 1, bits))
            })
            .collect();
        let wide_register_ref = if wide_regs.is_empty() {
            None
        } else {
            self.runtime_id(intrinsics::RUNTIME_GC_REGISTER_WIDE)
                .map(|id| self.module.declare_func_in_func(id, &mut ctx.func))
        };
        let enum_register_id = self.runtime_id(intrinsics::RUNTIME_ENUM_REGISTER);
        let enum_register_ref =
            enum_register_id.map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let type_register_id = self.runtime_id(intrinsics::RUNTIME_TYPE_REGISTER);
        let type_register_ref =
            type_register_id.map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        // Resolve each registration's data symbols to in-function refs.
        let ptr = self.pointer_type();
        let resolved: Vec<ResolvedReflect> = registrations
            .iter()
            .map(|r| ResolvedReflect {
                type_id: r.type_id,
                name: self.module.declare_data_in_func(r.name_id, &mut ctx.func),
                is_struct: r.is_struct,
                field_count: r.field_count,
                names: r
                    .names_arr
                    .map(|d| self.module.declare_data_in_func(d, &mut ctx.func)),
                type_ids: r
                    .type_ids_arr
                    .map(|d| self.module.declare_data_in_func(d, &mut ctx.func)),
                gc: r
                    .gc_arr
                    .map(|d| self.module.declare_data_in_func(d, &mut ctx.func)),
            })
            .collect();
        // Resolve the global-init step: the GC root-push intrinsic, each
        // heap-valued global's data slot, and the synthesized initializer
        // function. All are gathered here so the builder closure below only
        // touches resolved in-function references.
        let push_root_ref = self
            .runtime_id(intrinsics::RUNTIME_GC_PUSH_ROOT)
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        // The main thread runs compiled Raven for the whole program, so it is
        // in the collector's "running" set from entry to exit.
        let enter_running_ref = self
            .runtime_id(intrinsics::RUNTIME_GC_ENTER_RUNNING)
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let enable_young_ref = self
            .runtime_id(intrinsics::RUNTIME_GC_ENABLE_YOUNG)
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let exit_running_ref = self
            .runtime_id(intrinsics::RUNTIME_GC_EXIT_RUNNING)
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let global_root_ids: Vec<DataId> = self.global_roots.clone();
        let global_root_gvs: Vec<_> = global_root_ids
            .iter()
            .map(|d| self.module.declare_data_in_func(*d, &mut ctx.func))
            .collect();
        // The REPL calls the initializers from its guarded `main` instead.
        let init_ref = self
            .functions
            .get(crate::hir::GLOBALS_INIT_FN)
            .copied()
            .filter(|_| self.jit.is_none())
            .map(|id| self.module.declare_func_in_func(id, &mut ctx.func));
        let mut builder_ctx = FunctionBuilderContext::new();
        {
            let frontend = self.module.isa().frontend_config();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
            let block = builder.create_block();
            builder.switch_to_block(block);
            builder.seal_block(block);
            if let Some(set) = set_accessor_ref {
                let f = builder.ins().func_addr(ptr_ty, accessor_ref);
                builder.ins().call(set, &[f]);
            }
            if let Some(register) = debug_register {
                let table = builder.ins().symbol_value(ptr_ty, debug_table);
                builder.ins().call(register, &[table]);
            }
            // Enter the running set first: the main thread runs compiled Raven,
            // so a parallel collection must wait for it to reach a safepoint.
            if let Some(enter) = enter_running_ref {
                builder.ins().call(enter, &[]);
            }
            if let Some(enable) = enable_young_ref {
                builder.ins().call(enable, &[]);
            }
            // Register every struct and enum descriptor with the
            // collector before running the program, so any value the
            // program builds is traceable from its first allocation.
            if let Some(reg) = register_ref {
                for d in &descriptors {
                    let id = builder.ins().iconst(types::I32, d.type_id as i64);
                    let mask = builder.ins().iconst(types::I64, d.ptr_mask as i64);
                    builder.ins().call(reg, &[id, mask]);
                }
            }
            // Register each enum variant's own mask for discriminant-aware
            // tracing, so a value is traced by its active variant, not the union.
            if let Some(ereg) = enum_register_ref {
                for &(tid, variant, mask) in &enum_regs {
                    let id = builder.ins().iconst(types::I32, tid as i64);
                    let v = builder.ins().iconst(types::I32, variant as i64);
                    let m = builder.ins().iconst(types::I64, mask as i64);
                    builder.ins().call(ereg, &[id, v, m]);
                }
            }
            if let Some(wreg) = wide_register_ref {
                for &(tid, variant, word, bits) in &wide_regs {
                    let id = builder.ins().iconst(types::I32, tid as i64);
                    let v = builder.ins().iconst(types::I32, variant as i64);
                    let w = builder.ins().iconst(types::I32, word as i64);
                    let b = builder.ins().iconst(types::I64, bits as i64);
                    builder.ins().call(wreg, &[id, v, w, b]);
                }
            }
            // Register runtime reflection metadata so a boxed value can
            // report its name and walk its fields.
            if let Some(treg) = type_register_ref {
                let null = builder.ins().iconst(ptr, 0);
                for r in &resolved {
                    let tid = builder.ins().iconst(types::I32, r.type_id as i64);
                    let name = builder.ins().symbol_value(ptr, r.name);
                    let is_struct = builder
                        .ins()
                        .iconst(types::I32, if r.is_struct { 1 } else { 0 });
                    let fc = builder.ins().iconst(types::I32, r.field_count as i64);
                    let names = r
                        .names
                        .map(|gv| builder.ins().symbol_value(ptr, gv))
                        .unwrap_or(null);
                    let type_ids = r
                        .type_ids
                        .map(|gv| builder.ins().symbol_value(ptr, gv))
                        .unwrap_or(null);
                    let gc =
                        r.gc.map(|gv| builder.ins().symbol_value(ptr, gv))
                            .unwrap_or(null);
                    builder
                        .ins()
                        .call(treg, &[tid, name, is_struct, fc, names, type_ids, gc]);
                }
            }
            // Root every heap-valued global's data slot for the whole
            // program, then run the global initializers, both before `main`.
            // Rooting first means an allocation inside an initializer sees the
            // already-initialized globals (and the not-yet-initialized ones as
            // null, which the collector skips).
            if let Some(push) = push_root_ref {
                for gv in &global_root_gvs {
                    let addr = builder.ins().symbol_value(ptr, *gv);
                    builder.ins().call(push, &[addr]);
                }
            }
            if let Some(init) = init_ref {
                builder.ins().call(init, &[]);
            }
            // The Raven `main` returns unit, so there is no result value
            // to forward; the call is emitted purely for its effects.
            builder.ins().call(callee, &[]);
            // Leave the running set before exiting.
            if let Some(exit) = exit_running_ref {
                builder.ins().call(exit, &[]);
            }
            let zero = builder.ins().iconst(types::I32, 0);
            builder.ins().return_(&[zero]);
            builder.finalize(frontend);
        }

        self.module
            .define_function(shim, &mut ctx)
            .map_err(|e| CodegenError::Codegen(format!("define main shim: {}", e)))?;
        Ok(())
    }

    fn build_one(&mut self, func: &MirFunction) -> Result<(FuncId, Context, String), CodegenError> {
        let func_id = self
            .functions
            .get(&func.name)
            .copied()
            .expect("function declared in declare_functions");
        let sig = self.signature_for(func)?;
        let mut ctx = Context::new();
        ctx.func.signature = sig;

        {
            let mut lowering = FunctionLowering::new(self, &mut ctx.func, func);
            lowering.lower()?;
        }
        Ok((func_id, ctx, func.name.clone()))
    }

    /// Consume the context and return the Cranelift `ObjectProduct`
    /// that knows how to serialize itself to bytes.
    pub fn finish(self) -> ObjectProduct {
        match self.module {
            Backend::Object(m) => (*m).finish(),
            Backend::Jit(_) => panic!("finish called on a JIT module"),
        }
    }

    /// Finalize a JIT module and return it with the address of `main`.
    pub fn finish_jit(self) -> Result<(cranelift_jit::JITModule, *const u8), CodegenError> {
        let shim = self.main_entry.as_ref().map(|m| m.shim);
        let Backend::Jit(m) = self.module else {
            panic!("finish_jit called on an object module");
        };
        let mut m = *m;
        // cranelift-jit panics on a symbol it cannot resolve (an extern
        // function no loaded library defines); report that as an error.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let finalized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            m.finalize_definitions().map_err(CodegenError::from)
        }));
        std::panic::set_hook(hook);
        match finalized {
            Ok(r) => r?,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                let name = msg.strip_prefix("can't resolve symbol ").unwrap_or(&msg);
                return Err(CodegenError::Codegen(format!(
                    "cannot find the C symbol `{name}` in the runtime or any loaded library"
                )));
            }
        }
        let shim = shim.ok_or_else(|| CodegenError::Codegen("the program has no main".into()))?;
        let main = m.get_finalized_function(shim);
        Ok((m, main))
    }

    /// Build a Cranelift `Signature` from a MIR function's parameter
    /// and return types.
    pub fn signature_for(&self, func: &MirFunction) -> Result<Signature, CodegenError> {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.call_conv = self.module.target_config().default_call_conv;
        for param_local in &func.params {
            let decl = func.local_decl(*param_local);
            if let Some(ty) = super::function::cranelift_ty(&decl.ty, self.pointer_type()) {
                sig.params.push(AbiParam::new(ty));
            }
        }
        if let Some(ty) = super::function::cranelift_ty(&func.ret_ty, self.pointer_type()) {
            sig.returns.push(AbiParam::new(ty));
        }
        let _ = MirType::Unit; // pull import into scope for the lint pass
        Ok(sig)
    }
}
