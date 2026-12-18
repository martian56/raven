//! Raven compiler entry point.
//!
//! Supports:
//!   raven build <source.rv> [-o <output>] [--static]
//!     Compile a single source file to a native executable.
//!   raven help | --help | -h     Print usage.
//!   raven version | --version | -V   Print the compiler version.
//!   raven <file.rv> [args...]    Same as `raven run`.
//!   raven                        Start the REPL, or print usage when stdin
//!                                is not a terminal.
//!
//! The `build` subcommand runs the entire pipeline (lex, parse,
//! resolve, type check, HIR, MIR) and feeds the resulting `MirProgram`
//! to the Cranelift back end. The relocatable object is then linked
//! with the `raven-runtime` staticlib by the toolchain-aware linker
//! (MSVC `link.exe` on windows-msvc, `cc` elsewhere). The reusable
//! pipeline lives in `raven::driver` so `rvpm build` can drive it with a
//! package context.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use raven::driver::{self, DriverError};
use raven::exit_status::{crash_description, exit_byte};

/// Stack size for the compiler worker thread.
///
/// Lowering, type checking, and codegen recurse on the structure of the
/// program, so a deeply nested expression drives the recursion as deep
/// as the nesting. The default main-thread stack (1 MB on Windows) is
/// too small for ordinary nesting in debug builds, where stack frames
/// are large. Run the work on a thread with a generous stack instead,
/// the same approach rustc takes. The reservation is virtual address
/// space; the OS commits pages only as they are touched.
const COMPILER_STACK_SIZE: usize = 512 * 1024 * 1024;

fn main() -> ExitCode {
    let worker = std::thread::Builder::new()
        .stack_size(COMPILER_STACK_SIZE)
        .spawn(run)
        .expect("spawn compiler worker thread");
    match worker.join() {
        Ok(code) => code,
        Err(_) => ExitCode::from(101),
    }
}

fn run() -> ExitCode {
    // Collect arguments with `args_os` rather than `args`. On Unix an argument
    // is an arbitrary byte string, and `args` panics when one is not valid
    // UTF-8, so a non-UTF-8 source path would crash the compiler before it
    // could report an ordinary diagnostic. Source paths flow through as
    // `OsString`, preserving the bytes; only the subcommand is matched as text.
    let args: Vec<OsString> = std::env::args_os().collect();
    let Some(first) = args.get(1) else {
        if raven::repl::wanted() {
            return ExitCode::from(raven::repl::run());
        }
        print_usage();
        return ExitCode::SUCCESS;
    };
    match first.to_str() {
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("--version") | Some("-V") | Some("version") => {
            print_version();
            ExitCode::SUCCESS
        }
        Some("build") if wants_help(&args[2..]) => {
            println!("Usage: raven build <file.rv> [-o <output>] [--static]");
            println!();
            println!("Compiles a single source file to a native executable. Use rvpm build");
            println!("for packages with dependencies.");
            println!();
            println!("  --static   Link a fully static Linux binary against musl (needs musl-gcc");
            println!("             and the musl runtime library)");
            ExitCode::SUCCESS
        }
        Some("build") => match run_build(&args[2..]) {
            Ok(()) => ExitCode::SUCCESS,
            // A rendered source diagnostic prints verbatim; it carries its own
            // `error:` header, so the `raven:` prefix would only get in the way.
            Err(BuildError::Driver(DriverError::Diagnostic(s))) => {
                eprint!("{}", s);
                ExitCode::from(1)
            }
            Err(e) => {
                eprintln!("raven: {}", e);
                ExitCode::from(1)
            }
        },
        Some("fmt") => run_fmt(&args[2..]),
        Some("check") => run_check(&args[2..]),
        Some("run") => run_program(&args[2..]),
        Some("lsp") => run_lsp(&args[2..]),
        _ if is_source_file(first) => run_program(&args[1..]),
        _ => {
            eprintln!("raven: unknown subcommand '{}'", first.to_string_lossy());
            eprintln!("Run 'raven help' for usage.");
            ExitCode::from(2)
        }
    }
}

/// Whether a first argument that names no command is a program to run:
/// a path ending in `.rv`, or an existing file.
fn is_source_file(arg: &OsStr) -> bool {
    !is_flag(arg)
        && (Path::new(arg).extension().is_some_and(|e| e == "rv") || Path::new(arg).is_file())
}

fn print_version() {
    println!("raven {}", env!("CARGO_PKG_VERSION"));
}

fn print_usage() {
    println!("raven: the Raven compiler");
    println!();
    println!("Usage:");
    println!("  raven <command> [arguments]");
    println!("  raven <file.rv> [args...]       Same as 'raven run <file.rv> [args...]'");
    println!("  raven                           Start the interactive REPL");
    println!();
    println!("Commands:");
    println!("  build <file.rv> [-o <output>]   Compile a source file to a native executable");
    println!("  run <file.rv> [args...]         Compile and run a source file");
    println!("  check <file.rv>...              Type-check source files without building them");
    println!("  fmt <file.rv>... [--write | --check]");
    println!("                                  Print formatted source, rewrite it, or verify it");
    println!("  lsp                             Start the language server on stdio");
    println!("  help                            Print this message");
    println!("  version                         Print the compiler version");
    println!();
    println!("Options:");
    println!("  -h, --help                      Print this message");
    println!("  -V, --version                   Print the compiler version");
    println!();
    println!("To manage packages, use the 'rvpm' command.");
}

fn run_build(rest: &[OsString]) -> Result<(), BuildError> {
    let opts = parse_build_args(rest)?;
    // Refuse to write the executable over the input source. The compiler reads
    // the source first and the linker writes the output last, so `-o` pointing
    // at the source would silently replace it with the binary; a typo there
    // could destroy the only copy of the file.
    if same_file(&opts.input, &opts.output) {
        return Err(BuildError::Args(format!(
            "refusing to overwrite the input source `{}` with the build output; pass a different -o path",
            opts.input.display()
        )));
    }
    // The single-file `raven build` has no package context, so external
    // (`github.com/...`) imports stay deferred and surface as unresolved.
    // Package-aware builds go through `rvpm build`.
    let native = raven::codegen::linker::NativeLink {
        static_link: opts.static_link,
        ..Default::default()
    };
    driver::build_binary_native(&opts.input, &opts.output, None, &native)
        .map_err(BuildError::Driver)
}

/// Whether two paths refer to the same file. Canonicalization resolves `.`,
/// `..`, symlinks, and case differences; when the output does not exist yet it
/// cannot be the input, so the paths are compared as written.
fn same_file(input: &Path, output: &Path) -> bool {
    match (std::fs::canonicalize(input), std::fs::canonicalize(output)) {
        (Ok(a), Ok(b)) => a == b,
        _ => input == output,
    }
}

#[derive(Debug)]
struct BuildOpts {
    input: PathBuf,
    output: PathBuf,
    static_link: bool,
}

/// Whether an argument is an option flag, i.e. begins with `-`. The leading
/// byte is checked directly so the test works for arguments that are not valid
/// UTF-8 (a non-UTF-8 source path is treated as a positional, not a flag).
fn is_flag(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().first() == Some(&b'-')
}

fn parse_build_args(args: &[OsString]) -> Result<BuildOpts, BuildError> {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut static_link = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-o" || a == "--output" {
            i += 1;
            if i >= args.len() {
                return Err(BuildError::Args("expected an output path after -o".into()));
            }
            // The path keeps its original bytes; a non-UTF-8 path then surfaces
            // as an ordinary "no such file" diagnostic from the driver.
            output = Some(PathBuf::from(&args[i]));
        } else if a == "--static" {
            static_link = true;
        } else if is_flag(a) {
            return Err(BuildError::Args(format!(
                "unknown flag `{}`",
                a.to_string_lossy()
            )));
        } else if input.is_none() {
            input = Some(PathBuf::from(a));
        } else {
            return Err(BuildError::Args(format!(
                "unexpected positional argument `{}`",
                a.to_string_lossy()
            )));
        }
        i += 1;
    }
    let input = input.ok_or_else(|| BuildError::Args("missing input source file".into()))?;
    let output = output.unwrap_or_else(|| default_output_for(&input));
    Ok(BuildOpts {
        input,
        output,
        static_link,
    })
}

fn default_output_for(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("a")
        .to_string();
    if cfg!(windows) {
        PathBuf::from(format!("{}.exe", stem))
    } else {
        PathBuf::from(stem)
    }
}

#[derive(Debug)]
enum BuildError {
    Args(String),
    Driver(DriverError),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Args(s) => write!(f, "{}", s),
            BuildError::Driver(e) => write!(f, "{}", e),
        }
    }
}

fn report(e: DriverError) -> ExitCode {
    match e {
        DriverError::Diagnostic(s) => eprint!("{}", s),
        other => eprintln!("raven: {}", other),
    }
    ExitCode::from(1)
}

fn wants_help(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

/// Report a usage error for `cmd` and return the usage exit code.
fn usage_error(cmd: &str, message: impl std::fmt::Display) -> ExitCode {
    eprintln!("raven: {}", message);
    eprintln!("Run 'raven {} --help' for usage.", cmd);
    ExitCode::from(2)
}

/// The `[fmt]` widths from the nearest `rv.toml` above `file`, or the
/// defaults when there is none.
fn fmt_widths_for(file: &Path) -> (u32, u32) {
    let defaults = (
        raven::manifest::DEFAULT_INDENT_WIDTH,
        raven::format::DEFAULT_WRAP_WIDTH,
    );
    let Ok(abs) = std::path::absolute(file) else {
        return defaults;
    };
    for dir in abs.ancestors().skip(1) {
        let manifest = dir.join("rv.toml");
        if manifest.is_file() {
            return raven::manifest::Manifest::load(&manifest)
                .map(|m| (m.fmt.indent_width, m.fmt.wrap_width))
                .unwrap_or(defaults);
        }
    }
    defaults
}

fn run_fmt(args: &[OsString]) -> ExitCode {
    if wants_help(args) {
        println!("Usage: raven fmt <file.rv>... [--write | --check]");
        println!();
        println!("Prints the formatted source by default. --write (-w) rewrites the");
        println!("files in place; --check lists files that are not formatted and exits");
        println!("non-zero without writing. [fmt] settings come from the nearest rv.toml.");
        return ExitCode::SUCCESS;
    }
    let mut write = false;
    let mut check = false;
    let mut files: Vec<&OsString> = Vec::new();
    for a in args {
        if a == "--write" || a == "-w" {
            write = true;
        } else if a == "--check" {
            check = true;
        } else if is_flag(a) {
            return usage_error("fmt", format!("unknown flag `{}`", a.to_string_lossy()));
        } else {
            files.push(a);
        }
    }
    if write && check {
        return usage_error("fmt", "--write and --check cannot be combined");
    }
    if files.is_empty() {
        return usage_error("fmt", "fmt needs at least one file");
    }
    let mut failed = false;
    let mut unformatted: Vec<&Path> = Vec::new();
    for f in files {
        let path = Path::new(f);
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("raven: read {}: {}", path.display(), e);
                failed = true;
                continue;
            }
        };
        let (indent, wrap) = fmt_widths_for(path);
        match raven::format::format_source_with_opts(&src, indent, wrap) {
            Ok(out) if check => {
                if out != src.replace("\r\n", "\n") {
                    unformatted.push(path);
                }
            }
            Ok(out) if write => {
                if out != src {
                    if let Err(e) = std::fs::write(path, out) {
                        eprintln!("raven: write {}: {}", path.display(), e);
                        failed = true;
                    }
                }
            }
            Ok(out) => print!("{}", out),
            Err(e) => {
                eprint!("{}", e.display(path, &src));
                failed = true;
            }
        }
    }
    if !unformatted.is_empty() {
        eprintln!("The following files are not formatted:");
        for p in &unformatted {
            eprintln!("  {}", p.display());
        }
        failed = true;
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_check(args: &[OsString]) -> ExitCode {
    if wants_help(args) {
        println!("Usage: raven check <file.rv>...");
        println!();
        println!("Type-checks each file without building it.");
        return ExitCode::SUCCESS;
    }
    if let Some(flag) = args.iter().find(|a| is_flag(a)) {
        return usage_error(
            "check",
            format!("unknown flag `{}`", flag.to_string_lossy()),
        );
    }
    if args.is_empty() {
        return usage_error("check", "check needs a file");
    }
    let mut failed = false;
    for file in args {
        let path = Path::new(file);
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("raven: read {}: {}", path.display(), e);
                failed = true;
                continue;
            }
        };
        if let Err(e) = driver::check(&src, path, None) {
            let _ = report(e);
            failed = true;
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn run_lsp(args: &[OsString]) -> ExitCode {
    if wants_help(args) {
        println!("Usage: raven lsp");
        println!();
        println!("Serves the Language Server Protocol on stdin and stdout, for editors.");
        return ExitCode::SUCCESS;
    }
    // Editors pass `--stdio`; stdio is the only transport.
    if let Some(flag) = args.iter().find(|a| *a != "--stdio") {
        return usage_error(
            "lsp",
            format!("unexpected argument `{}`", flag.to_string_lossy()),
        );
    }
    match raven::lsp::run_stdio() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("raven: lsp: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_program(args: &[OsString]) -> ExitCode {
    let Some(file) = args.first() else {
        return usage_error("run", "run needs a file");
    };
    if file == "--help" || file == "-h" {
        println!("Usage: raven run <file.rv> [--] [args...]");
        println!();
        println!("Compiles the file and runs it, passing the remaining arguments to the");
        println!("program (a leading `--` is dropped) and exiting with its exit code.");
        return ExitCode::SUCCESS;
    }
    if is_flag(file) {
        return usage_error("run", format!("unknown flag `{}`", file.to_string_lossy()));
    }
    let input = Path::new(file);
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "main".into());
    let exe = std::env::temp_dir().join(format!(
        "raven-run-{}-{}{}",
        stem,
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    if let Err(e) = driver::build_binary(input, &exe, None) {
        return report(e);
    }
    let status = std::process::Command::new(&exe)
        .args(program_args(&args[1..]))
        .status();
    let _ = std::fs::remove_file(&exe);
    match status {
        Ok(s) => {
            if let Some(msg) = crash_description(&s) {
                eprintln!("raven: the program crashed: {msg}");
            }
            ExitCode::from(exit_byte(&s))
        }
        Err(e) => {
            eprintln!("raven: run {}: {}", exe.display(), e);
            ExitCode::from(1)
        }
    }
}

/// The arguments `raven run` passes to the program: everything after the
/// file, minus a leading `--` separator.
fn program_args(rest: &[OsString]) -> &[OsString] {
    match rest.split_first() {
        Some((first, tail)) if first == "--" => tail,
        _ => rest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_drops_the_leading_separator() {
        let args: Vec<OsString> = ["--", "-n", "3", "--", "x"]
            .iter()
            .map(OsString::from)
            .collect();
        assert_eq!(program_args(&args), &args[1..]);
        assert_eq!(program_args(&args[1..]), &args[1..]);
        assert!(program_args(&[]).is_empty());
    }

    #[test]
    fn same_file_detects_the_input_as_output() {
        // A per-process directory so parallel test runs do not collide.
        let dir = std::env::temp_dir().join(format!("raven_same_file_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("prog.rv");
        std::fs::write(&src, "fun main() {}\n").unwrap();

        // The output pointing at the existing source is the same file, even
        // when written with a `.` segment.
        assert!(same_file(&src, &src));
        assert!(same_file(&src, &dir.join(".").join("prog.rv")));

        // A distinct (non-existent) output path is not the input.
        assert!(!same_file(&src, &dir.join("prog.exe")));

        std::fs::remove_dir_all(&dir).ok();
    }

    // A non-UTF-8 source path must reach the build pipeline with its bytes
    // intact instead of panicking while the arguments are collected.
    #[cfg(unix)]
    #[test]
    fn build_args_keep_non_utf8_input_path() {
        use std::os::unix::ffi::OsStringExt;

        let input = OsString::from_vec(b"bad-\xff.rv".to_vec());
        let opts = parse_build_args(std::slice::from_ref(&input)).expect("non-UTF-8 path parses");
        assert_eq!(opts.input.as_os_str(), input.as_os_str());
    }
}
