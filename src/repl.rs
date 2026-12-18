//! The interactive interpreter `raven` starts with no arguments.
//!
//! Each input is compiled into a whole program: the input first, then the
//! definitions earlier inputs made, then a typed declaration for each
//! variable they bound. Cranelift compiles it into memory and the program
//! runs in this process, against the runtime loaded as a shared library.
//! Variables live in slots the REPL owns, so a later program reads the
//! values an earlier one stored, and no statement runs twice.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::ast::{DeclKind, PatternKind, StmtKind};
use crate::codegen::{JitGlobals, StructDescriptor};
use crate::driver::{self, DriverError, ReplLowering};

/// The file name diagnostics show for an input.
const INPUT_NAME: &str = "<repl>";

/// Set to start the REPL when stdin is not a terminal (used by tests).
pub const FORCE_ENV: &str = "RAVEN_FORCE_REPL";

const HELPERS: &str = r#"
extern "C" {
    fun raven_waitgroup_new() -> int
    fun raven_waitgroup_add(id: int, delta: int)
    fun raven_waitgroup_wait(id: int)
    fun raven_waitgroup_free(id: int)
    fun raven_panic_guard_new(wait_group: int) -> int
    fun raven_panic_guard_arm(id: int)
    fun raven_panic_guard_panicked(id: int) -> bool
    fun raven_panic_guard_message(id: int) -> str
    fun raven_panic_guard_free(id: int)
    fun raven_io_eprint(s: str)
}

fun __repl_show[T: ToString](value: T) {
    let text = value.repr()
    if text != "()" {
        print(text)
    }
}

fun __repl_entry() {
    let wg = raven_waitgroup_new()
    raven_waitgroup_add(wg, 1)
    let guard = raven_panic_guard_new(wg)
    spawn {
        raven_panic_guard_arm(guard)
        main()
        raven_waitgroup_add(wg, -1)
    }
    raven_waitgroup_wait(wg)
    raven_waitgroup_free(wg)
    if raven_panic_guard_panicked(guard) {
        let message = raven_panic_guard_message(guard)
        if message == "KeyboardInterrupt" {
            raven_io_eprint("KeyboardInterrupt\n")
        } else {
            raven_io_eprint("raven panic: ${message}\n")
        }
    }
    raven_panic_guard_free(guard)
}
"#;

/// The runtime as a loaded shared library.
struct Runtime {
    lib: Arc<libloading::Library>,
    push_root: unsafe extern "C" fn(*mut *mut u8),
    flush: unsafe extern "C" fn(),
    interrupts: unsafe extern "C" fn() -> bool,
}

impl Runtime {
    fn load() -> Result<Runtime, String> {
        let path = locate_runtime_dylib().ok_or_else(|| {
            format!(
                "could not find the runtime library ({}); build it with `cargo build -p raven-runtime` or set RAVEN_RUNTIME_DYLIB",
                dylib_name()
            )
        })?;
        // SAFETY: the runtime library runs no code on load beyond the
        // platform's own initialization.
        let lib = unsafe { libloading::Library::new(&path) }.map_err(|e| {
            let why = std::error::Error::source(&e).map_or(e.to_string(), |s| s.to_string());
            #[cfg(target_os = "linux")]
            if why.contains("static TLS") {
                preload_and_restart(&path);
            }
            format!("load {}: {why}", path.display())
        })?;
        // SAFETY: both symbols are `extern "C"` functions with these types.
        let (push_root, flush, interrupts) = unsafe {
            let push = *lib
                .get::<unsafe extern "C" fn(*mut *mut u8)>(b"raven_gc_push_root")
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let flush = *lib
                .get::<unsafe extern "C" fn()>(b"raven_stdout_flush")
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let interrupts = *lib
                .get::<unsafe extern "C" fn() -> bool>(b"raven_repl_interrupts")
                .map_err(|e| format!("{}: {e}", path.display()))?;
            (push, flush, interrupts)
        };
        Ok(Runtime {
            lib: Arc::new(lib),
            push_root,
            flush,
            interrupts,
        })
    }
}

/// Set while the REPL runs with the runtime preloaded: an `x` followed by
/// the caller's own `LD_PRELOAD`.
#[cfg(target_os = "linux")]
const PRELOAD_ENV: &str = "RAVEN_REPL_PRELOAD";

#[cfg(target_os = "linux")]
static RESTARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The runtime's allocator uses initial-exec thread-locals, which glibc can
/// only place in a library loaded at startup. Start this program again with
/// the runtime in `LD_PRELOAD`; returns only if that fails.
#[cfg(target_os = "linux")]
fn preload_and_restart(lib: &Path) {
    use std::os::unix::process::CommandExt;
    if RESTARTED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let old = std::env::var_os("LD_PRELOAD").unwrap_or_default();
    let mut preload = lib.as_os_str().to_os_string();
    if !old.is_empty() {
        preload.push(":");
        preload.push(&old);
    }
    let mut mark = std::ffi::OsString::from("x");
    mark.push(&old);
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("LD_PRELOAD", preload)
        .env(PRELOAD_ENV, mark)
        .exec();
}

/// Undo `preload_and_restart`'s environment, so programs the session
/// starts do not inherit the runtime.
#[cfg(target_os = "linux")]
fn restore_preload() {
    use std::os::unix::ffi::OsStringExt;
    let Some(mark) = std::env::var_os(PRELOAD_ENV) else {
        return;
    };
    RESTARTED.store(true, std::sync::atomic::Ordering::Relaxed);
    std::env::remove_var(PRELOAD_ENV);
    let mut old = mark.into_vec();
    if !old.is_empty() {
        old.remove(0);
    }
    if old.is_empty() {
        std::env::remove_var("LD_PRELOAD");
    } else {
        std::env::set_var("LD_PRELOAD", std::ffi::OsString::from_vec(old));
    }
}

fn dylib_name() -> &'static str {
    if cfg!(windows) {
        "raven_runtime.dll"
    } else {
        "libraven_runtime.so"
    }
}

fn locate_runtime_dylib() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RAVEN_RUNTIME_DYLIB") {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = std::env::var_os("RAVEN_RUNTIME_LIB") {
        let p = PathBuf::from(p).with_file_name(dylib_name());
        if p.is_file() {
            return Some(p);
        }
    }
    driver::runtime_paths_named(dylib_name())
        .into_iter()
        .find(|p| p.is_file())
}

/// A variable an earlier input bound.
struct Var {
    name: String,
    mutable: bool,
    ty: String,
}

/// One definition an earlier input made, keyed so a redefinition
/// replaces it.
struct Def {
    key: String,
    /// The name a variable or another definition would clash with.
    name: Option<String>,
    text: String,
    /// A class, enum, or trait: redefining it invalidates values of it.
    is_type: bool,
}

/// What the input's top level holds.
struct Shape {
    defs: Vec<Def>,
    /// Names the input binds at the top level.
    binds: Vec<String>,
    runs: bool,
    defines_main: bool,
    /// The text of each top-level `let`.
    lets: HashMap<String, String>,
    /// Imported names bound under another name, as (name, local name).
    aliases: Vec<(String, String)>,
}

/// A slot holding one global's value. Boxed so the address is stable.
type Cell = Box<u64>;

struct Session {
    runtime: Runtime,
    defs: Vec<Def>,
    vars: Vec<Var>,
    /// Global slots by symbol. A slot is never freed: code and closures
    /// from earlier inputs may still refer to it.
    cells: HashMap<String, Cell>,
    /// Slots of a rebound variable, kept alive for the same reason.
    retired: Vec<Cell>,
    initialized: HashSet<String>,
    descriptors: BTreeMap<String, StructDescriptor>,
    next_type_id: u32,
    /// Local names of imports renamed with `as`, by imported name. A
    /// checked type names the imported type, which the program can only
    /// spell with the local name.
    aliases: HashMap<String, String>,
    /// Compiled programs, kept because values they built point into them.
    programs: Vec<cranelift_jit::JITModule>,
    timings: bool,
}

/// Global symbol of a module variable.
fn global_symbol(name: &str) -> String {
    format!("__raven_global_{name}")
}

fn flag_symbol(name: &str) -> String {
    global_symbol(&format!("{name}.set"))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
}

impl Session {
    fn new(runtime: Runtime) -> Session {
        Session {
            runtime,
            defs: Vec::new(),
            vars: Vec::new(),
            cells: HashMap::new(),
            retired: Vec::new(),
            initialized: HashSet::new(),
            descriptors: BTreeMap::new(),
            next_type_id: 0,
            aliases: HashMap::new(),
            programs: Vec::new(),
            timings: std::env::var_os("RAVEN_TIMINGS").is_some(),
        }
    }

    /// Build the program for `input`, leaving out what it replaces. Also
    /// returns the line of each variable declaration it adds.
    fn program(&self, input: &str, shape: &Shape) -> (String, Vec<(usize, String)>) {
        let replaced: HashSet<&str> = shape.defs.iter().map(|d| d.key.as_str()).collect();
        let names: HashSet<&str> = shape
            .defs
            .iter()
            .filter_map(|d| d.name.as_deref())
            .chain(shape.binds.iter().map(String::as_str))
            .collect();
        let mut src = String::with_capacity(input.len() + 1024);
        src.push_str(input);
        src.push('\n');
        for d in &self.defs {
            let named = d.name.as_deref().is_some_and(|n| names.contains(n));
            if !replaced.contains(d.key.as_str()) && !named {
                src.push_str(&d.text);
                src.push('\n');
            }
        }
        let mut lines = Vec::new();
        for v in self.live_vars(shape) {
            if names.contains(v.name.as_str()) {
                continue;
            }
            lines.push((src.lines().count() + 1, v.name.clone()));
            let kw = if v.mutable { "var" } else { "let" };
            src.push_str(&format!("{kw} {}: {}\n", v.name, v.ty));
        }
        if shape.runs {
            src.push_str(HELPERS);
        }
        (src, lines)
    }

    /// Types the input defines differently from before.
    fn changed_types(&self, shape: &Shape) -> HashSet<String> {
        shape
            .defs
            .iter()
            .filter(|d| d.is_type && self.defs.iter().any(|o| o.key == d.key && o.text != d.text))
            .filter_map(|d| d.name.clone())
            .collect()
    }

    /// Variables that survive the input's type redefinitions.
    fn live_vars<'a>(&'a self, shape: &Shape) -> impl Iterator<Item = &'a Var> + 'a {
        let types = self.changed_types(shape);
        self.vars
            .iter()
            .filter(move |v| !words(&v.ty).any(|w| types.contains(w)))
    }

    /// Compile and run one complete input.
    fn eval(&mut self, input: &str) -> Result<(), String> {
        let started = Instant::now();
        let shape = match shape_of(input) {
            Some(s) => s,
            None => Shape {
                defs: Vec::new(),
                binds: Vec::new(),
                runs: true,
                defines_main: false,
                lets: HashMap::new(),
                aliases: Vec::new(),
            },
        };
        if shape.defines_main {
            return Err(
                "the REPL runs your statements as `main`, so it cannot define `fun main`".into(),
            );
        }
        let path = Path::new(INPUT_NAME);
        let mut echo = true;
        let (mir, vars, initializes) = loop {
            let (source, var_lines) = self.program(input, &shape);
            let mut lowering = ReplLowering {
                echo,
                initialized: &self.initialized,
                vars: Vec::new(),
                initializes: Vec::new(),
            };
            match driver::lower_repl(&source, path, &mut lowering) {
                Ok(mir) => break (mir, lowering.vars, lowering.initializes),
                // A value with no `repr` (a function, say) does not echo.
                Err(_) if echo && shape.runs => echo = false,
                Err(e) => {
                    let e = render(e);
                    // A kept variable whose type cannot be named here would
                    // break every later input: drop it and try again.
                    let bad = error_lines(&e);
                    let stale: Vec<String> = var_lines
                        .into_iter()
                        .filter(|(l, _)| bad.contains(l))
                        .map(|(_, n)| n)
                        .collect();
                    if stale.is_empty() {
                        return Err(e);
                    }
                    for name in &stale {
                        eprintln!("note: `{name}` was dropped: its type cannot be named here");
                    }
                    self.vars.retain(|v| !stale.contains(&v.name));
                    echo = true;
                }
            }
        };
        let lowered = started.elapsed();
        self.retire_types(&shape);
        self.aliases.extend(shape.aliases.iter().cloned());
        let Some(mir) = mir else {
            self.commit_defs(shape.defs);
            return Ok(());
        };

        // Slots: a rebound variable gets fresh ones unless its type is
        // unchanged, so stored closures of earlier inputs stay sound.
        for name in &shape.binds {
            let new_ty = vars
                .iter()
                .find(|v| &v.name == name)
                .and_then(|v| v.ty.clone());
            let keep = self
                .vars
                .iter()
                .any(|v| &v.name == name && Some(&v.ty) == new_ty.as_ref());
            if !keep {
                for sym in [global_symbol(name), flag_symbol(name)] {
                    if let Some(old) = self.cells.remove(&sym) {
                        self.retired.push(old);
                    }
                }
            }
        }
        let mut external = HashSet::new();
        for g in &mir.globals {
            external.insert(g.name.clone());
            if !self.cells.contains_key(&g.name) {
                let mut cell: Cell = Box::new(0);
                if crate::codegen::layout::is_gc_pointer(&g.ty) {
                    // SAFETY: the slot is boxed and never freed, and holds
                    // null until the program stores a pointer.
                    unsafe { (self.runtime.push_root)(&mut *cell as *mut u64 as *mut *mut u8) };
                }
                self.cells.insert(g.name.clone(), cell);
            }
        }
        let addrs: HashMap<String, usize> = self
            .cells
            .iter()
            .map(|(k, v)| (k.clone(), &**v as *const u64 as usize))
            .collect();
        let lib = self.runtime.lib.clone();
        let lookup = Box::new(move |name: &str| -> Option<*const u8> {
            if let Some(a) = addrs.get(name) {
                return Some(*a as *const u8);
            }
            // SAFETY: only the symbol's address is read.
            unsafe { lib.get::<*const u8>(name.as_bytes()) }
                .ok()
                .map(|s| *s)
        });
        let jit = crate::codegen::compile_jit(
            &mir,
            JitGlobals { external },
            self.descriptors.clone(),
            self.next_type_id,
            lookup,
        )
        .map_err(|e| format!("raven: {e}"))?;
        self.descriptors = jit.descriptors;
        self.next_type_id = jit.next_type_id;
        let main = jit.main;
        self.programs.push(jit.module);
        let compiled = started.elapsed();

        // SAFETY: `main` is the program's `int main(void)` entry shim, and
        // the interrupt switch is a plain runtime call.
        let entry: extern "C" fn() -> i32 = unsafe {
            (self.runtime.interrupts)();
            std::mem::transmute(main)
        };
        entry();
        // SAFETY: plain runtime call.
        unsafe { (self.runtime.flush)() };
        self.initialized.extend(initializes);

        for v in vars {
            if !shape.binds.contains(&v.name) {
                continue;
            }
            if v.initialized_early {
                // Kept as written, since a constant reads its initializer;
                // the initializer itself does not run again.
                if let Some(text) = shape.lets.get(&v.name) {
                    self.vars.retain(|o| o.name != v.name);
                    self.commit_defs(vec![Def {
                        key: format!("let {}", v.name),
                        name: Some(v.name.clone()),
                        text: text.clone(),
                        is_type: false,
                    }]);
                }
                continue;
            }
            let set = self
                .cells
                .get(&flag_symbol(&v.name))
                .is_some_and(|c| (**c & 0xff) != 0);
            if !set {
                continue;
            }
            let Some(ty) = v.ty.map(|t| self.local_names(&t)) else {
                eprintln!(
                    "note: `{}` is not kept for later inputs: its type cannot be written down",
                    v.name
                );
                continue;
            };
            self.vars.retain(|o| o.name != v.name);
            let early = format!("let {}", v.name);
            self.defs.retain(|d| d.key != early);
            self.vars.push(Var {
                name: v.name,
                mutable: v.mutable,
                ty,
            });
        }
        self.commit_defs(shape.defs);
        if self.timings {
            eprintln!(
                "  (front end {:.1} ms, codegen {:.1} ms)",
                lowered.as_secs_f64() * 1000.0,
                (compiled - lowered).as_secs_f64() * 1000.0
            );
        }
        Ok(())
    }

    /// `ty` with each imported name renamed by `as` spelled by its local
    /// name.
    fn local_names(&self, ty: &str) -> String {
        let mut out = String::with_capacity(ty.len());
        let mut word = String::new();
        for c in ty.chars().chain(std::iter::once(' ')) {
            if c.is_alphanumeric() || c == '_' {
                word.push(c);
                continue;
            }
            out.push_str(self.aliases.get(&word).map_or(&word, |a| a));
            word.clear();
            out.push(c);
        }
        out.pop();
        out
    }

    /// Forget what a redefined type invalidates: variables of it, and its
    /// type ids, so new values get new ones.
    fn retire_types(&mut self, shape: &Shape) {
        let types = self.changed_types(shape);
        if types.is_empty() {
            return;
        }
        self.vars.retain(|v| {
            let stale = words(&v.ty).any(|w| types.contains(w));
            if stale {
                eprintln!("note: `{}` was dropped: its type was redefined", v.name);
            }
            !stale
        });
        self.descriptors
            .retain(|k, _| !types.iter().any(|t| k.contains(t.as_str())));
    }

    fn commit_defs(&mut self, defs: Vec<Def>) {
        for d in defs {
            if let Some(name) = &d.name {
                self.vars.retain(|v| &v.name != name);
            }
            match self.defs.iter_mut().find(|o| o.key == d.key) {
                Some(old) => *old = d,
                None => self.defs.push(d),
            }
        }
    }
}

/// The lines of the input program a rendered diagnostic points at.
fn error_lines(rendered: &str) -> HashSet<usize> {
    let marker = format!("{INPUT_NAME}:");
    rendered
        .match_indices(&marker)
        .filter_map(|(i, _)| {
            let rest = &rendered[i + marker.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

fn render(e: DriverError) -> String {
    match e {
        DriverError::Diagnostic(s) => s.trim_end().to_string(),
        other => format!("raven: {other}"),
    }
}

/// Split `input` into its definitions and what it binds and runs.
/// `None` when it does not parse; the full compile reports why.
fn shape_of(input: &str) -> Option<Shape> {
    let tokens = crate::lexer::Lexer::new(input.to_string(), PathBuf::from(INPUT_NAME))
        .tokenize()
        .ok()?;
    let file = crate::parser::parse_syntax(&tokens).ok()?;
    let mut shape = Shape {
        defs: Vec::new(),
        binds: Vec::new(),
        runs: false,
        defines_main: false,
        lets: HashMap::new(),
        aliases: Vec::new(),
    };
    let mut prev_end = 0;
    for d in &file.items {
        let end = d.span.end.min(input.len());
        let text = input.get(prev_end..end).unwrap_or("").trim().to_string();
        prev_end = end;
        let header = |t: &str| -> String {
            let h = t.split('{').next().unwrap_or(t);
            h.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let (key, name, is_type) = match &d.kind {
            DeclKind::Stmt(s) => {
                shape.runs = true;
                if let StmtKind::LetTuple { pattern, .. } = &s.kind {
                    bind_names(pattern, &mut shape.binds);
                }
                continue;
            }
            DeclKind::Let(l) => {
                shape.runs = true;
                shape.binds.push(l.name.clone());
                shape.lets.insert(l.name.clone(), text);
                continue;
            }
            DeclKind::Import(i) => {
                for s in &i.selectors {
                    if let Some(alias) = &s.alias {
                        shape.aliases.push((s.name.clone(), alias.clone()));
                    }
                }
                (
                    text.split_whitespace().collect::<Vec<_>>().join(" "),
                    None,
                    false,
                )
            }
            DeclKind::Function(f) => {
                if f.name == "main" {
                    shape.defines_main = true;
                }
                (format!("fun {}", f.name), Some(f.name.clone()), false)
            }
            DeclKind::Struct(s) => (format!("type {}", s.name), Some(s.name.clone()), true),
            DeclKind::Enum(e) => (format!("type {}", e.name), Some(e.name.clone()), true),
            DeclKind::Trait(t) => (format!("type {}", t.name), Some(t.name.clone()), true),
            DeclKind::Const(c) => (format!("const {}", c.name), Some(c.name.clone()), false),
            DeclKind::Macro(m) => (format!("macro {}", m.name), None, false),
            DeclKind::Impl(_) => (format!("impl {}", header(&text)), None, false),
            DeclKind::Extern(_) | DeclKind::MacroCall(_) => (
                text.split_whitespace().collect::<Vec<_>>().join(" "),
                None,
                false,
            ),
        };
        shape.defs.push(Def {
            key,
            name,
            text,
            is_type,
        });
    }
    Some(shape)
}

fn bind_names(p: &crate::ast::Pattern, out: &mut Vec<String>) {
    match &p.kind {
        PatternKind::Ident(n) => out.push(n.clone()),
        PatternKind::As { pattern, name, .. } => {
            out.push(name.clone());
            bind_names(pattern, out);
        }
        PatternKind::Tuple { elements, .. } => elements.iter().for_each(|e| bind_names(e, out)),
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => prefix
            .iter()
            .chain(suffix.iter())
            .chain(rest.as_deref())
            .for_each(|e| bind_names(e, out)),
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(inner) => bind_names(inner, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        PatternKind::Or(alts) => {
            if let Some(first) = alts.first() {
                bind_names(first, out);
            }
        }
        _ => {}
    }
}

/// Whether `src` stops inside a bracket, block string, or block comment,
/// so the input continues on the next line.
pub fn is_incomplete(src: &str) -> bool {
    use crate::error::{LexError, RavenError};
    use crate::lexer::TokenKind;
    match crate::lexer::Lexer::new(src.to_string(), PathBuf::from(INPUT_NAME)).tokenize() {
        Err(RavenError::Lex(
            LexError::UnterminatedBlockString | LexError::UnterminatedBlockComment,
            ..,
        )) => true,
        Err(_) => false,
        Ok(tokens) => {
            let mut depth: i64 = 0;
            for t in &tokens {
                match t.kind {
                    TokenKind::LParen | TokenKind::LBrace | TokenKind::LBracket => depth += 1,
                    TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket => depth -= 1,
                    _ => {}
                }
            }
            depth > 0
        }
    }
}

enum Line {
    Text(String),
    Interrupted,
    Eof,
}

enum Reader {
    Editor(Box<rustyline::DefaultEditor>, Option<PathBuf>),
    Pipe(std::io::StdinLock<'static>),
}

impl Reader {
    fn new(interactive: bool) -> Reader {
        if interactive {
            if let Ok(mut ed) = rustyline::DefaultEditor::new() {
                let history = history_path();
                if let Some(h) = &history {
                    let _ = ed.load_history(h);
                }
                return Reader::Editor(Box::new(ed), history);
            }
        }
        Reader::Pipe(std::io::stdin().lock())
    }

    fn read(&mut self, prompt: &str) -> Line {
        match self {
            Reader::Editor(ed, _) => match ed.readline(prompt) {
                Ok(l) => Line::Text(l),
                Err(rustyline::error::ReadlineError::Interrupted) => Line::Interrupted,
                Err(_) => Line::Eof,
            },
            Reader::Pipe(stdin) => {
                let mut l = String::new();
                match stdin.read_line(&mut l) {
                    Ok(0) | Err(_) => Line::Eof,
                    Ok(_) => {
                        let trimmed = l.trim_end_matches(['\n', '\r']).len();
                        l.truncate(trimmed);
                        Line::Text(l)
                    }
                }
            }
        }
    }

    fn remember(&mut self, entry: &str) {
        if let Reader::Editor(ed, history) = self {
            let _ = ed.add_history_entry(entry);
            if let Some(h) = history {
                let _ = ed.save_history(h);
            }
        }
    }
}

fn history_path() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".raven_history"))
}

/// Whether `raven` with no arguments should start the REPL.
pub fn wanted() -> bool {
    std::io::stdin().is_terminal() || std::env::var_os(FORCE_ENV).is_some()
}

/// Run the REPL until end of input or `exit()`. Returns the exit code.
pub fn run() -> u8 {
    let interactive = std::io::stdin().is_terminal();
    #[cfg(target_os = "linux")]
    restore_preload();
    let runtime = match Runtime::load() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("raven: {e}");
            return 1;
        }
    };
    // Never dropped: goroutines an input started may still run while the
    // process exits, using the runtime library and the slots.
    let mut session = std::mem::ManuallyDrop::new(Session::new(runtime));
    let mut reader = Reader::new(interactive);
    if interactive {
        println!(
            "Raven {} REPL. Type exit() or press Ctrl-D to quit.",
            env!("CARGO_PKG_VERSION")
        );
    }
    let (first, more) = if interactive {
        (">>> ", "... ")
    } else {
        ("", "")
    };
    loop {
        let mut buf = String::new();
        let mut prompt = first;
        let done = loop {
            match reader.read(prompt) {
                Line::Eof => break buf.trim().is_empty(),
                Line::Interrupted => {
                    buf.clear();
                    break false;
                }
                Line::Text(l) => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&l);
                    if !is_incomplete(&buf) {
                        break false;
                    }
                    prompt = more;
                }
            }
        };
        let input = buf.trim();
        if !input.is_empty() {
            reader.remember(input);
            if matches!(input, "exit()" | "quit()") {
                return 0;
            }
            if let Err(e) = session.eval(input) {
                eprintln!("{e}");
            }
            let _ = std::io::stdout().flush();
        }
        if done {
            return 0;
        }
    }
}
