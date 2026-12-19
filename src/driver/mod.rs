//! Compile pipeline orchestration shared by the `raven` and `rvpm`
//! binaries.
//!
//! The `raven` binary compiles a single source file; `rvpm build` compiles
//! a package entry file with a package context so external
//! (`github.com/...`) imports resolve through the rvpm cache. Both drive
//! the same pipeline here: lex, parse, expand (bundled stdlib plus local
//! and external modules), resolve, type check, lower to HIR then MIR, emit
//! an object with Cranelift, and link it with the `raven-runtime`
//! staticlib.
//!
//! The single difference between the two is the optional
//! [`PackageContext`]: with it, external imports are read from the cache;
//! without it (the plain `raven build` path), an external import stays
//! deferred and surfaces as an unresolved import, exactly as before.

use std::path::{Path, PathBuf};

use crate::codegen::linker::{self, RuntimeStaticLib};
use crate::codegen::{self, CodegenError};
use crate::hir::lower_file;
use crate::lexer::Lexer;
use crate::mir::lower_program;
use crate::parser::parse_with_macros_all;
use crate::resolve::{expand_with_stdlib_ctx, resolve_file_ctx_all, FsLoader, PackageContext};
use crate::tycheck::check_file_all;

/// An error from the compile pipeline or the link step.
#[derive(Debug)]
pub enum DriverError {
    Io(String),
    Frontend(String),
    /// A fully rendered, multi-line source diagnostic (headline, pointer,
    /// help/notes). Printed verbatim, without the `raven:` prefix.
    Diagnostic(String),
    Codegen(CodegenError),
    RuntimeMissing,
}

/// Render one front-end [`RavenError`], reading the offending span's file
/// when it differs from the entry file (for example an error inside a local
/// module or a dependency).
fn render_one(e: &crate::error::RavenError, input: &Path, source: &str) -> String {
    e.display(&source_for(e.span(), input, source))
}

/// The text of the file `span` points into.
fn source_for<'a>(
    span: &crate::span::Span,
    input: &Path,
    source: &'a str,
) -> std::borrow::Cow<'a, str> {
    let span_file = match span.interpolation_origin() {
        Some((file, _)) => std::sync::Arc::new(file),
        None => span.file.clone(),
    };
    let bundled = span_file
        .to_str()
        .and_then(|f| f.strip_prefix("<bundled>/std/"))
        .and_then(|f| f.strip_suffix(".rv"))
        .and_then(crate::resolve::stdlib::bundled_source);
    if let Some(text) = bundled {
        std::borrow::Cow::Borrowed(text)
    } else if span_file.as_path() == input {
        std::borrow::Cow::Borrowed(source)
    } else {
        match std::fs::read_to_string(span_file.as_path()) {
            Ok(s) => std::borrow::Cow::Owned(s),
            Err(_) => std::borrow::Cow::Borrowed(source),
        }
    }
}

/// Print warnings to stderr. They never fail the build.
fn print_warnings(warnings: &[crate::error::Warning], input: &Path, source: &str) {
    for w in warnings {
        eprintln!("{}", w.display(&source_for(w.span(), input, source)));
    }
}

/// Without a package context a `github.com/...` import cannot resolve; stop
/// on the import line instead of at the names it would have brought in.
fn package_imports(
    file: &crate::ast::File,
    input: &Path,
    source: &str,
    ctx: Option<&PackageContext>,
) -> Result<(), DriverError> {
    crate::resolve::reject_package_imports(ctx.is_none());
    match ctx {
        Some(_) => Ok(()),
        None => crate::resolve::unresolvable_package_import(file)
            .map_or(Ok(()), |e| Err(frontend_diag(e, input, source))),
    }
}

/// Render a single front-end error into a [`DriverError::Diagnostic`].
fn frontend_diag(e: crate::error::RavenError, input: &Path, source: &str) -> DriverError {
    DriverError::Diagnostic(render_one(&e, input, source))
}

/// Render every collected front-end error into one [`DriverError::Diagnostic`],
/// separated by a blank line, so a compile reports all of them at once.
fn frontend_diags(
    errors: Vec<crate::error::RavenError>,
    input: &Path,
    source: &str,
) -> DriverError {
    let rendered: Vec<String> = errors
        .iter()
        .map(|e| render_one(e, input, source))
        .collect();
    DriverError::Diagnostic(rendered.join("\n"))
}

impl From<CodegenError> for DriverError {
    fn from(e: CodegenError) -> Self {
        DriverError::Codegen(e)
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Io(s) => write!(f, "io: {}", s),
            DriverError::Frontend(s) => write!(f, "frontend: {}", s),
            DriverError::Diagnostic(s) => f.write_str(s),
            DriverError::Codegen(e) => write!(f, "{}", e),
            DriverError::RuntimeMissing => f.write_str(
                "could not locate raven_runtime staticlib; build it with `cargo build -p raven-runtime` or set RAVEN_RUNTIME_LIB",
            ),
        }
    }
}

impl std::error::Error for DriverError {}

/// Compile `input` to a native executable at `output`.
///
/// When `ctx` is `Some`, external (`github.com/...`) imports in the program
/// (and its local and external modules) resolve through the rvpm cache.
/// When `None`, the pipeline behaves exactly as a single-file `raven build`.
pub fn build_binary(
    input: &Path,
    output: &Path,
    ctx: Option<&PackageContext>,
) -> Result<(), DriverError> {
    build_binary_native(input, output, ctx, &linker::NativeLink::default())
}

/// Compile `input` to a native executable like [`build_binary`], additionally
/// linking the `native` inputs (compiled C objects, Windows resources, `-l`
/// libraries, and raw linker arguments) gathered by rvpm.
pub fn build_binary_native(
    input: &Path,
    output: &Path,
    ctx: Option<&PackageContext>,
    native: &linker::NativeLink,
) -> Result<(), DriverError> {
    let source = std::fs::read_to_string(input)
        .map_err(|e| DriverError::Io(format!("read {}: {}", input.display(), e)))?;

    let object_bytes = compile_to_object(&source, input, ctx)?;
    if let Some(p) = std::env::var_os("RAVEN_DUMP_OBJ") {
        let _ = std::fs::write(p, &object_bytes);
    }

    let runtime = if native.static_link {
        locate_musl_runtime_staticlib()?
    } else {
        locate_runtime_staticlib()?
    };
    let tmp = TempDir::new()?;
    let object_path = tmp.path().join("raven_program.o");
    std::fs::write(&object_path, &object_bytes)
        .map_err(|e| DriverError::Io(format!("write object: {}", e)))?;

    let mut t = PhaseTimer::new();
    linker::link(&object_path, &runtime, native, output).map_err(DriverError::from)?;
    t.mark("link");
    Ok(())
}

/// Per-phase timings, printed when `RAVEN_TIMINGS` is set.
struct PhaseTimer {
    on: bool,
    last: std::time::Instant,
}

impl PhaseTimer {
    fn new() -> Self {
        PhaseTimer {
            on: std::env::var_os("RAVEN_TIMINGS").is_some(),
            last: std::time::Instant::now(),
        }
    }

    fn mark(&mut self, phase: &str) {
        if self.on {
            let now = std::time::Instant::now();
            eprintln!(
                "{phase:>16}: {:>8.1} ms",
                (now - self.last).as_secs_f64() * 1000.0
            );
            self.last = now;
        }
    }
}

/// Type-check `source` and its modules without producing code. Runs the front
/// end through type checking but stops before HIR/MIR/codegen, so it needs no
/// `main` function and no runtime staticlib. `rvpm build` uses this for a
/// library, which has no executable entry to compile to a binary.
pub fn check(source: &str, input: &Path, ctx: Option<&PackageContext>) -> Result<(), DriverError> {
    begin_compilation();
    let tokens = Lexer::new(source.to_string(), input.to_path_buf())
        .tokenize()
        .map_err(|e| frontend_diag(e, input, source))?;
    let (macro_table, tokens, macro_def_sites) =
        crate::resolve::expand_file_macros(&tokens, &mut FsLoader)
            .map_err(|e| frontend_diag(e, input, source))?;
    let (file, interp_def_sites) = parse_with_macros_all(&tokens, macro_table)
        .map_err(|es| frontend_diags(es, input, source))?;
    package_imports(&file, input, source, ctx)?;
    let (file, module_def_sites) =
        expand_with_stdlib_ctx(&file, ctx).map_err(|e| frontend_diag(e, input, source))?;
    // Merge the entry file's macro def-sites with those a macro expanded inside a
    // `"${...}"` interpolation fragment introduced and those from imported
    // modules' macros, so the resolver treats every macro-introduced free
    // identifier the same way, regardless of where the macro was defined.
    let mut macro_def_sites = macro_def_sites;
    macro_def_sites.extend(interp_def_sites);
    macro_def_sites.extend(module_def_sites);
    let mut loader = FsLoader;
    let resolved = resolve_file_ctx_all(&file, &mut loader, ctx, macro_def_sites)
        .map_err(|es| frontend_diags(es, input, source))?;
    let typed = check_file_all(&resolved).map_err(|es| frontend_diags(es, input, source))?;
    print_warnings(&typed.warnings, input, source);
    Ok(())
}

/// Run the front and middle ends and Cranelift to produce a relocatable
/// object for `source`. Threads `ctx` through expansion and resolution.
pub fn compile_to_object(
    source: &str,
    input: &Path,
    ctx: Option<&PackageContext>,
) -> Result<Vec<u8>, DriverError> {
    let mir = lower_to_mir(source, input, ctx)?;
    let mut t = PhaseTimer::new();
    let object = codegen::compile_program(&mir).map_err(DriverError::from)?;
    t.mark("codegen");
    Ok(object)
}

/// Run the front and middle ends, stopping at the optimized MIR.
pub fn lower_to_mir(
    source: &str,
    input: &Path,
    ctx: Option<&PackageContext>,
) -> Result<crate::mir::MirProgram, DriverError> {
    lower_inner(source, input, ctx, None).map(|m| m.expect("a program has a main"))
}

/// What the REPL asks of one compile, and what it learns from it.
pub struct ReplLowering<'a> {
    /// Print the value of each bare expression statement.
    pub echo: bool,
    /// Globals an earlier input already initialized; their initializers
    /// are left out so they run once per session.
    pub initialized: &'a std::collections::HashSet<String>,
    /// Out: the module variables the input file declares.
    pub vars: Vec<ReplVar>,
    /// Out: the globals whose initializers this program runs.
    pub initializes: Vec<String>,
}

/// A module variable of a REPL input.
pub struct ReplVar {
    pub name: String,
    pub mutable: bool,
    /// Its type in source syntax, when it has one that can be written.
    pub ty: Option<String>,
    /// It kept its initializer, which runs before the script: a constant
    /// reads it.
    pub initialized_early: bool,
}

/// Compile a REPL program to MIR. Returns `None` when the input has no
/// statements to run, after checking it.
pub fn lower_repl(
    source: &str,
    input: &Path,
    repl: &mut ReplLowering<'_>,
) -> Result<Option<crate::mir::MirProgram>, DriverError> {
    lower_inner(source, input, None, Some(repl))
}

/// `ty` written as source, or `None` for a type a declaration cannot name.
/// A type from another module keeps its module-qualified name, which the
/// caller spells the way the program imported it.
pub fn source_type(ty: &crate::tycheck::Ty) -> Option<String> {
    use crate::tycheck::Ty;
    let list = |args: &[Ty]| -> Option<String> {
        let parts: Option<Vec<String>> = args.iter().map(source_type).collect();
        Some(parts?.join(", "))
    };
    Some(match ty {
        Ty::Unit => "Unit".into(),
        Ty::Bool => "bool".into(),
        Ty::Int => "int".into(),
        Ty::Float => "float".into(),
        Ty::Char => "char".into(),
        Ty::Str => "str".into(),
        Ty::Any => "Any".into(),
        Ty::Struct { name, args, .. } | Ty::Enum { name, args, .. } => {
            let bare = name.rsplit('.').next().unwrap_or(name);
            match bare {
                "Map" => format!("dict[{}]", list(args)?),
                "Set" => format!("set[{}]", list(args)?),
                n if n.starts_with("Tuple") && n[5..].parse::<usize>() == Ok(args.len()) => {
                    format!("({})", list(args)?)
                }
                _ if args.is_empty() => name.clone(),
                _ => format!("{name}[{}]", list(args)?),
            }
        }
        Ty::Option(t) => format!("Option[{}]", source_type(t)?),
        Ty::Result(t, e) => format!("Result[{}, {}]", source_type(t)?, source_type(e)?),
        Ty::List(t) => format!("list[{}]", source_type(t)?),
        Ty::Function { params, ret } => format!("fun({}) -> {}", list(params)?, source_type(ret)?),
        Ty::Dyn { name, args, .. } if args.is_empty() => format!("dyn {name}"),
        Ty::Dyn { name, args, .. } => format!("dyn {name}[{}]", list(args)?),
        Ty::Ffi(crate::tycheck::ty::FfiTy::CPtr(t)) => format!("CPtr[{}]", source_type(t)?),
        Ty::Ffi(f) => f.to_string(),
        Ty::SelfTy(_) | Ty::Param(_) | Ty::Var(_) | Ty::Error => return None,
    })
}

/// The entry file's module variables, with their checked types.
fn repl_vars(typed: &crate::tycheck::TypedFile<'_>, input: &Path) -> Vec<ReplVar> {
    use crate::ast::DeclKind;
    let mut out = Vec::new();
    for (i, d) in typed.resolved.file.items.iter().enumerate() {
        let DeclKind::Let(l) = &d.kind else {
            continue;
        };
        if d.span.file.as_path() != input {
            continue;
        }
        let ty = typed
            .env
            .statics
            .get(&crate::resolve::DeclId(i))
            .and_then(source_type);
        out.push(ReplVar {
            name: l.name.clone(),
            mutable: l.mutable,
            ty,
            initialized_early: l.init.is_some(),
        });
    }
    out
}

/// Drop the initializers of globals an earlier REPL input already ran,
/// recording the ones that remain, and run those from `main`, inside the
/// REPL's panic guard, rather than before it.
fn skip_initialized(hir: &mut crate::hir::HirProgram, repl: &mut ReplLowering<'_>) {
    use crate::hir::{HirAssignTarget, HirExpr, HirExprKind, HirItemKind, HirStmt, HirStmtKind};
    use crate::tycheck::Ty;
    repl.initializes.clear();
    let has_init = hir.items.iter().any(
        |i| matches!(&i.kind, HirItemKind::Function(f) if f.name == crate::hir::GLOBALS_INIT_FN),
    );
    for item in &mut hir.items {
        let HirItemKind::Function(f) = &mut item.kind else {
            continue;
        };
        if f.name != "main" || !has_init {
            continue;
        }
        let Some(body) = &mut f.body else {
            continue;
        };
        let span = body.span.clone();
        let unit_fn = Ty::Function {
            params: Vec::new(),
            ret: Box::new(Ty::Unit),
        };
        let call = HirExpr {
            kind: HirExprKind::Call {
                callee: Box::new(HirExpr {
                    kind: HirExprKind::FnRef(crate::hir::GLOBALS_INIT_FN.to_string()),
                    ty: unit_fn,
                    span: span.clone(),
                }),
                args: Vec::new(),
                type_args: Vec::new(),
            },
            ty: Ty::Unit,
            span: span.clone(),
        };
        body.stmts.insert(
            0,
            HirStmt {
                kind: HirStmtKind::Expr(call),
                span,
            },
        );
    }
    for item in &mut hir.items {
        let HirItemKind::Function(f) = &mut item.kind else {
            continue;
        };
        if f.name != crate::hir::GLOBALS_INIT_FN {
            continue;
        }
        let Some(body) = &mut f.body else {
            continue;
        };
        body.stmts.retain(|s| match &s.kind {
            HirStmtKind::Assign {
                target: HirAssignTarget::Global { name },
                ..
            } => {
                if repl.initialized.contains(name) {
                    false
                } else {
                    repl.initializes.push(name.clone());
                    true
                }
            }
            _ => true,
        });
    }
}

fn lower_inner(
    source: &str,
    input: &Path,
    ctx: Option<&PackageContext>,
    mut repl: Option<&mut ReplLowering<'_>>,
) -> Result<Option<crate::mir::MirProgram>, DriverError> {
    begin_compilation();
    let mut t = PhaseTimer::new();
    let tokens = Lexer::new(source.to_string(), input.to_path_buf())
        .tokenize()
        .map_err(|e| frontend_diag(e, input, source))?;
    // Collect the file's macro table from the original token stream (before
    // the definitions are stripped) so a macro call inside a `"${...}"`
    // interpolation fragment can be expanded while that fragment is parsed.
    let (macro_table, tokens, macro_def_sites) =
        crate::resolve::expand_file_macros(&tokens, &mut FsLoader)
            .map_err(|e| frontend_diag(e, input, source))?;
    crate::parser::set_repl_script(
        repl.as_ref()
            .map(|r| crate::parser::ReplScript { echo: r.echo }),
    );
    let parsed = parse_with_macros_all(&tokens, macro_table);
    crate::parser::set_repl_script(None);
    let (file, interp_def_sites) = parsed.map_err(|es| frontend_diags(es, input, source))?;
    package_imports(&file, input, source, ctx)?;
    t.mark("lex+parse");
    let (file, module_def_sites) =
        expand_with_stdlib_ctx(&file, ctx).map_err(|e| frontend_diag(e, input, source))?;
    t.mark("expand modules");
    // Merge the entry file's macro def-sites with those a macro expanded inside a
    // `"${...}"` interpolation fragment introduced and those from imported
    // modules' macros, so the resolver treats every macro-introduced free
    // identifier the same way, regardless of where the macro was defined.
    let mut macro_def_sites = macro_def_sites;
    macro_def_sites.extend(interp_def_sites);
    macro_def_sites.extend(module_def_sites);
    let mut loader = FsLoader;
    let resolved = resolve_file_ctx_all(&file, &mut loader, ctx, macro_def_sites)
        .map_err(|es| frontend_diags(es, input, source))?;
    t.mark("resolve");
    let typed = crate::tycheck::check_file_lazy(&resolved)
        .map_err(|es| frontend_diags(es, input, source))?;
    print_warnings(&typed.warnings, input, source);
    t.mark("typecheck");
    if let Some(r) = repl.as_deref_mut() {
        r.vars = repl_vars(&typed, input);
        let has_main = file
            .items
            .iter()
            .any(|d| matches!(&d.kind, crate::ast::DeclKind::Function(f) if f.name == "main"));
        if !has_main {
            return Ok(None);
        }
    } else {
        check_entry_point(&file, input).map_err(|e| frontend_diag(e, input, source))?;
    }
    let mut hir = lower_file(&typed).map_err(|e| frontend_diag(e, input, source))?;
    if let Some(r) = repl.as_deref_mut() {
        skip_initialized(&mut hir, r);
    }
    t.mark("hir");
    let mut mir = lower_program(&hir).map_err(|e| frontend_diag(e, input, source))?;
    // A use of an implicit impl that only HIR or MIR introduces points at a
    // body the lazy check skipped. Check every body and lower again.
    if uses_skipped_implicit(&typed, &mir) {
        if std::env::var_os("RAVEN_TIMINGS").is_some() {
            eprintln!("  (an implicit impl is needed after checking; checking all bodies)");
        }
        let typed = check_file_all(&resolved).map_err(|es| frontend_diags(es, input, source))?;
        hir = lower_file(&typed).map_err(|e| frontend_diag(e, input, source))?;
        if let Some(r) = repl {
            skip_initialized(&mut hir, r);
        }
        mir = lower_program(&hir).map_err(|e| frontend_diag(e, input, source))?;
    }
    if std::env::var("RAVEN_DUMP_HIR").is_ok() {
        eprintln!("{}", crate::hir::pretty_program(&hir));
    }
    if std::env::var_os("RAVEN_NO_INLINE").is_none() {
        crate::mir::inline::inline_small_functions(&mut mir);
        crate::mir::shake::remove_unreachable(&mut mir);
    }
    if std::env::var_os("RAVEN_NO_COPYPROP").is_none() {
        crate::mir::copyprop::propagate_copies(&mut mir);
    }
    if std::env::var_os("RAVEN_NO_BCE").is_none() {
        crate::mir::bce::version_loops(&mut mir, std::env::var_os("RAVEN_NO_UNROLL").is_none());
    }
    t.mark("mir");
    if std::env::var("RAVEN_DUMP_MIR").is_ok() {
        eprintln!("{}", crate::mir::pretty::pretty_program(&mir));
    }
    Ok(Some(mir))
}

/// Whether `mir` calls a method of an implicitly derived impl whose body the
/// lazy type check skipped.
fn uses_skipped_implicit(
    typed: &crate::tycheck::TypedFile<'_>,
    mir: &crate::mir::MirProgram,
) -> bool {
    use crate::tycheck::Ty;
    use std::collections::HashSet;
    let env = &typed.env;
    if env.skipped_implicit.is_empty() {
        return false;
    }
    let mut skipped: HashSet<(String, &str)> = HashSet::new();
    for imp in &env.impls {
        if !crate::resolve::derive::is_implicit_span(&imp.span)
            || !env
                .skipped_implicit
                .contains(&crate::tycheck::env::span_key(&imp.span))
        {
            continue;
        }
        let (Ty::Struct { name, .. } | Ty::Enum { name, .. }) = imp.self_ty.strip_self() else {
            continue;
        };
        for m in imp.methods.keys() {
            skipped.insert((name.replace('_', "__"), m.as_str()));
        }
    }
    let defined: HashSet<&str> = mir.functions.iter().map(|f| f.name.as_str()).collect();
    let mut refs = Vec::new();
    for f in &mir.functions {
        crate::mir::shake::collect_refs(f, &mut refs);
    }
    refs.iter().any(|r| {
        if defined.contains(r.as_str()) {
            return false;
        }
        let Some((ty, rest)) = r.split_once('$') else {
            return false;
        };
        let method = rest.split('$').next().unwrap_or(rest);
        skipped.contains(&(mangled_type_head(ty).to_string(), method))
    })
}

/// The escaped type name at the front of a mangled type: everything before
/// the first single `_` (escaping doubles each `_` of the name itself).
fn mangled_type_head(ty: &str) -> &str {
    let bytes = ty.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            if bytes.get(i + 1) == Some(&b'_') {
                i += 2;
                continue;
            }
            return &ty[..i];
        }
        i += 1;
    }
    ty
}

/// Reset the per-compilation state so a second compile in this process
/// generates the same names and spans as the first.
pub fn begin_compilation() {
    crate::span::reset_copy_ids();
    crate::resolve::stdlib::clear_parse_caches();
    crate::error::clear_parse_warnings();
}

/// An executable needs `fun main()` with no parameters and no return type;
/// without this check a missing or odd `main` surfaces as a linker or
/// Cranelift verifier error.
fn check_entry_point(
    file: &crate::ast::File,
    input: &Path,
) -> Result<(), crate::error::RavenError> {
    use crate::ast::DeclKind;
    use crate::error::{RavenError, TypeError};
    let main = file.items.iter().find_map(|d| match &d.kind {
        DeclKind::Function(f) if f.name == "main" => Some(f),
        _ => None,
    });
    let Some(main) = main else {
        let span = crate::span::Span {
            file: std::sync::Arc::new(input.to_path_buf()),
            start: 0,
            end: 0,
            line: 1,
            col: 1,
        };
        return Err(RavenError::ty(
            TypeError::Custom("this program has no `main` function".into()),
            span,
        )
        .with_hint("add `fun main() { ... }`; `raven check` type-checks a file without one"));
    };
    if !main.params.is_empty() || !main.generics.is_empty() || main.ret.is_some() {
        return Err(RavenError::ty(
            TypeError::Custom("`main` must take no parameters and return nothing".into()),
            main.span.clone(),
        )
        .with_hint("write `fun main() { ... }`; read arguments with `std.env.args()`"));
    }
    Ok(())
}

/// Locate the `raven-runtime` staticlib next to the compiler binary, in
/// `../lib/raven/` relative to it, in the current directory's `target/`, or
/// via `RAVEN_RUNTIME_LIB`.
pub fn locate_runtime_staticlib() -> Result<RuntimeStaticLib, DriverError> {
    if let Ok(p) = std::env::var("RAVEN_RUNTIME_LIB") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok(RuntimeStaticLib { path: pb });
        }
    }
    for c in candidate_runtime_paths() {
        if c.is_file() {
            return Ok(RuntimeStaticLib { path: c });
        }
    }
    Err(DriverError::RuntimeMissing)
}

/// Locate the runtime staticlib built for `x86_64-unknown-linux-musl`, which
/// `raven build --static` links: `RAVEN_RUNTIME_LIB_MUSL`, then
/// `libraven_runtime_musl.a` where the regular runtime is looked for.
pub fn locate_musl_runtime_staticlib() -> Result<RuntimeStaticLib, DriverError> {
    if let Ok(p) = std::env::var("RAVEN_RUNTIME_LIB_MUSL") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok(RuntimeStaticLib { path: pb });
        }
    }
    runtime_paths_named("libraven_runtime_musl.a")
        .into_iter()
        .find(|c| c.is_file())
        .map(|path| RuntimeStaticLib { path })
        .ok_or_else(|| {
            DriverError::Io(
                "could not locate the musl runtime for --static (libraven_runtime_musl.a, shipped with the Linux release); set RAVEN_RUNTIME_LIB_MUSL to its path".to_string(),
            )
        })
}

fn candidate_runtime_paths() -> Vec<PathBuf> {
    let lib_name = if cfg!(windows) {
        "raven_runtime.lib"
    } else {
        "libraven_runtime.a"
    };
    runtime_paths_named(lib_name)
}

fn runtime_paths_named(lib_name: &str) -> Vec<PathBuf> {
    let mut out = runtime_paths_near_exe(lib_name);
    if let Ok(cwd) = std::env::current_dir() {
        for sub in [
            "target/debug",
            "target/release",
            "target\\debug",
            "target\\release",
        ] {
            out.push(cwd.join(sub).join(lib_name));
        }
    }
    out
}

/// Where an install or a build puts `lib_name` relative to the compiler:
/// next to it, in `deps/` or the parent directory, or in `../lib/raven/`.
pub fn runtime_paths_near_exe(lib_name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.parent().into_iter().flat_map(|d| {
            [
                d.to_path_buf(),
                d.join("deps"),
                d.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or(d.to_path_buf()),
            ]
        }) {
            out.push(dir.join(lib_name));
        }
        // The Linux packages install binaries to /usr/bin and the runtime to
        // /usr/lib/raven.
        if let Some(prefix) = exe.parent().and_then(|d| d.parent()) {
            out.push(prefix.join("lib").join("raven").join(lib_name));
        }
    }
    out
}

/// A temporary directory removed on drop, used to hold the intermediate
/// object file.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<TempDir, DriverError> {
        let mut base = std::env::temp_dir();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        base.push(format!("raven-build-{}-{}", pid, stamp));
        std::fs::create_dir_all(&base)
            .map_err(|e| DriverError::Io(format!("mkdir {}: {}", base.display(), e)))?;
        Ok(TempDir { path: base })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::{mangled_type_head, uses_skipped_implicit};
    use std::path::PathBuf;

    #[test]
    fn a_bundled_span_renders_the_bundled_source() {
        let span = crate::span::Span::new(
            std::sync::Arc::new(PathBuf::from("<bundled>/std/glob.rv")),
            0,
            1,
            1,
            1,
        );
        let text = super::source_for(&span, std::path::Path::new("main.rv"), "user source");
        assert!(text.starts_with("// std.glob"), "{text}");
    }

    #[test]
    fn mangled_type_head_stops_at_the_type_arguments() {
        assert_eq!(mangled_type_head("Point"), "Point");
        assert_eq!(mangled_type_head("Box_Int"), "Box");
        assert_eq!(mangled_type_head("My__Box_List_Int"), "My__Box");
    }

    // The checker must see every use of an implicit impl in these shapes, so
    // the lazy check needs no second, eager pass.
    #[test]
    fn lazy_check_sees_the_implicit_impls_a_program_uses() {
        let src = "class Point { x: int, y: int }\nclass Pair[T] { a: T, b: T }\nclass Key { k: str }\nclass Unused { z: int }\nfun show[T: ToString](x: T) -> str = \"${x}\"\nfun main() {\n    print(Point(x: 1, y: 2))\n    print(Pair(a: 1, b: 2) == Pair(a: 1, b: 3))\n    var d: dict[Key, int] = {}\n    d[Key(k: \"a\")] = 1\n    print(show([Point(x: 3, y: 4)]))\n    let u = Unused(z: 0)\n}\n";
        let tokens = crate::lexer::Lexer::new(src.to_string(), PathBuf::from("lazy.rv"))
            .tokenize()
            .expect("lex");
        let file = crate::parser::parse(&tokens).expect("parse");
        let file = crate::resolve::expand_with_stdlib(&file).expect("expand");
        let resolved =
            crate::resolve::resolve_file(&file, &mut crate::resolve::FsLoader).expect("resolve");
        let typed = crate::tycheck::check_file_lazy(&resolved).expect("check");
        let hir = crate::hir::lower_file(&typed).expect("hir");
        let mir = crate::mir::lower_program(&hir).expect("mir");
        assert!(!uses_skipped_implicit(&typed, &mir));
        assert!(!typed.env.skipped_implicit.is_empty());
    }
}
