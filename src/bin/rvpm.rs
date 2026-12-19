//! The rvpm package manager command line entry point.
//!
//! rvpm manages Raven packages described by an `rv.toml` manifest. This
//! binary is intentionally thin: it parses arguments and dispatches to
//! library code in `raven::manifest`, `raven::pkg`, `raven::lock`, and
//! `raven::ops`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use raven::exit_status::{crash_description, exit_byte};
use raven::format::format_source_with_opts;
use raven::lock::{self, LOCK_FILE_NAME};
use raven::manifest::init::{init_project, name_from_dir, InitError, ProjectKind};
use raven::manifest::Manifest;
use raven::ops;
use raven::pkg;
use raven::resolve::GithubPath;
use raven::workspace::{self, Workspace};

/// `rvpm build`/`run` invoke the compiler, which recurses deeply (derive
/// expansion, type checking), enough to overflow the default main-thread stack
/// in debug builds. Run the work on a thread with a generous stack, the same as
/// the `raven` CLI. The reservation is virtual address space; the OS commits
/// pages only as they are touched.
const COMPILER_STACK_SIZE: usize = 512 * 1024 * 1024;

fn main() -> ExitCode {
    let worker = std::thread::Builder::new()
        .stack_size(COMPILER_STACK_SIZE)
        .spawn(dispatch)
        .expect("spawn rvpm worker thread");
    match worker.join() {
        Ok(code) => code,
        Err(_) => ExitCode::from(101),
    }
}

fn dispatch() -> ExitCode {
    // Use `args_os` rather than `args`: on Unix an argument is an arbitrary byte
    // string and `args` panics when one is not valid UTF-8, which would crash
    // rvpm before it could report an ordinary error. rvpm's subcommands, package
    // names, and manifest fields are text, so a non-UTF-8 argument is rejected
    // with a diagnostic that names it instead of aborting with a panic.
    let mut args: Vec<String> = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(s) => args.push(s),
            Err(bad) => {
                eprintln!(
                    "rvpm: argument is not valid UTF-8: {}",
                    bad.to_string_lossy()
                );
                return ExitCode::from(1);
            }
        }
    }
    match args.first().map(String::as_str) {
        Some("help") if args.len() > 1 => match command_usage(&args[1]) {
            Some(usage) => {
                println!("{}", usage);
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("rvpm: unknown subcommand '{}'", args[1]);
                eprintln!("Run 'rvpm help' for usage.");
                ExitCode::from(2)
            }
        },
        None | Some("help") | Some("--help") | Some("-h") => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("--version") | Some("-V") | Some("version") => {
            println!("rvpm {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("init") => {
            let result = reject_extra_args(&args[1..], "init", &["--help", "-h", "--lib"], 1)
                .and_then(|()| cmd_init(&args[1..]));
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("rvpm: {}", e);
                    ExitCode::from(1)
                }
            }
        }
        Some("new") => match cmd_new(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rvpm: {}", e);
                ExitCode::from(1)
            }
        },
        Some("fetch") => match cmd_fetch(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rvpm: {}", e);
                ExitCode::from(1)
            }
        },
        Some("lock") => match cmd_lock(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rvpm: {}", e);
                ExitCode::from(1)
            }
        },
        Some("add") => run(cmd_add(&args[1..])),
        Some("search") => run(cmd_search(&args[1..])),
        Some("remove") => run(cmd_remove(&args[1..])),
        Some("install") => run(cmd_install(&args[1..])),
        Some("update") => run(cmd_update(&args[1..])),
        Some("build") => run(cmd_build(&args[1..])),
        Some("dist") => run(cmd_dist(&args[1..])),
        Some("run") => cmd_run(&args[1..]),
        Some("test") => cmd_test(&args[1..]),
        Some("doc") => run(cmd_doc(&args[1..])),
        Some("clean") => run(cmd_clean(&args[1..])),
        Some("fmt") => cmd_fmt(&args[1..]),
        Some("workspace") => run(cmd_workspace(&args[1..])),
        Some("cache") => match cmd_cache(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rvpm: {}", e);
                ExitCode::from(1)
            }
        },
        Some(other) => {
            eprintln!("rvpm: unknown subcommand '{}'", other);
            eprintln!("Run 'rvpm help' for usage.");
            ExitCode::from(2)
        }
    }
}

fn cmd_init(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", init_usage());
        return Ok(());
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let kind = if args.iter().any(|a| a == "--lib") {
        ProjectKind::Lib
    } else {
        ProjectKind::App
    };
    // The name is the first non-flag argument; default to the directory name.
    let name = match args.iter().find(|a| !a.starts_with('-')) {
        Some(n) => n.clone(),
        None => {
            let name = name_from_dir(&cwd);
            if !raven::manifest::is_valid_package_name(&name) {
                return Err(format!(
                    "{}\nhint: the name comes from the directory name; pass one explicitly, for example `rvpm init {}`",
                    InitError::InvalidName(name.clone()),
                    suggested_name(&name)
                ));
            }
            name
        }
    };
    let dir = PathBuf::from(".");
    init_project(&dir, &name, kind).map_err(|e| e.to_string())?;
    let label = match kind {
        ProjectKind::App => "package",
        ProjectKind::Lib => "library",
    };
    println!("Created {} '{}'", label, name);
    println!("  rv.toml");
    println!("  .gitignore");
    match kind {
        ProjectKind::App => println!("  src/main.rv"),
        ProjectKind::Lib => println!("  lib.rv"),
    }
    Ok(())
}

/// A valid package name close to `name`: other characters become `_`.
fn suggested_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with('-') {
        out.insert_str(0, "app");
    }
    out
}

/// Scaffold a new package in a fresh `<name>/` directory (vs `init`, which
/// scaffolds the current directory).
fn cmd_new(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", new_usage());
        return Ok(());
    }
    reject_extra_args(args, "new", &["--help", "-h", "--lib"], 1)?;
    let kind = if args.iter().any(|a| a == "--lib") {
        ProjectKind::Lib
    } else {
        ProjectKind::App
    };
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .ok_or_else(|| format!("new needs a directory name\n{}", new_usage()))?;
    let dir = PathBuf::from(target);
    if dir.join("rv.toml").exists() {
        return Err(format!("'{}' already contains an rv.toml", target));
    }
    // The package name is the final path component, so `rvpm new path/to/app`
    // names the package `app`.
    let name = Path::new(target)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target.as_str());
    if !raven::manifest::is_valid_package_name(name) {
        return Err(format!(
            "'{}' is not a valid package name; use only ASCII letters, digits, '-', and '_', and avoid reserved Windows device names",
            name
        ));
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    check_new_target_in_tree(&cwd, target)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    init_project(&dir, name, kind).map_err(|e| e.to_string())?;
    let label = match kind {
        ProjectKind::App => "package",
        ProjectKind::Lib => "library",
    };
    println!("Created {} '{}' in {}/", label, name, target);
    Ok(())
}

/// Keep an `rvpm new` target inside `cwd`. Two checks: a lexical one rejects a
/// `..` component, an absolute path, or a drive/root prefix (`C:\...`, `\...`,
/// `C:...`); a resolving one canonicalizes the target's deepest existing
/// ancestor and requires it to stay under `cwd`, so a symlinked intermediate
/// component (`link/app` with `link` pointing elsewhere) cannot escape the tree
/// the way a purely lexical check would miss.
fn check_new_target_in_tree(cwd: &Path, target: &str) -> Result<(), String> {
    use std::path::Component;
    if Path::new(target).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "target path '{}' must be a relative path inside the current directory",
            target
        ));
    }
    let root = cwd
        .canonicalize()
        .map_err(|e| format!("cannot resolve the current directory: {}", e))?;
    // Walk up from the target to its deepest component that exists on disk, then
    // canonicalize that (resolving any symlink). A not-yet-created target has no
    // entry to resolve, so the first existing ancestor is what matters.
    let target_path = cwd.join(target);
    let mut anchor = target_path.as_path();
    let resolved = loop {
        match anchor.canonicalize() {
            Ok(c) => break c,
            Err(_) => match anchor.parent() {
                Some(parent) => anchor = parent,
                None => return Ok(()),
            },
        }
    };
    if !resolved.starts_with(&root) {
        return Err(format!(
            "target path '{}' must resolve inside the current directory",
            target
        ));
    }
    Ok(())
}

/// Inspect or clear the shared package cache.
fn cmd_cache(args: &[String]) -> Result<(), String> {
    // Help is handled for the whole `cache` command, including its
    // subcommands (`rvpm cache dir --help`), before any subcommand runs.
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", cache_usage());
        return Ok(());
    }
    match args.first().map(String::as_str) {
        None => {
            println!("{}", cache_usage());
            Ok(())
        }
        Some("dir") => {
            reject_extra_args(&args[1..], "cache dir", &[], 0)?;
            println!("{}", pkg::cache_root().display());
            Ok(())
        }
        Some("list") => {
            reject_extra_args(&args[1..], "cache list", &[], 0)?;
            cache_list()
        }
        Some("clean") => cache_clean(&args[1..]),
        Some(other) => Err(format!(
            "unknown cache subcommand '{}'\n{}",
            other,
            cache_usage()
        )),
    }
}

/// List every cached `<host>/<user>/<repo>@<version>` directory.
fn cache_list() -> Result<(), String> {
    let root = pkg::cache_root();
    if !root.exists() {
        println!("cache is empty ({})", root.display());
        return Ok(());
    }
    let mut entries = Vec::new();
    for host in dir_names(&root)? {
        let host_dir = root.join(&host);
        for user in dir_names(&host_dir)? {
            let user_dir = host_dir.join(&user);
            for pkg_ver in dir_names(&user_dir)? {
                entries.push(format!("{}/{}/{}", host, user, pkg_ver));
            }
        }
    }
    if entries.is_empty() {
        println!("cache is empty ({})", root.display());
    } else {
        entries.sort();
        for e in &entries {
            println!("{}", e);
        }
    }
    Ok(())
}

/// Remove the whole cache, every cached version of one package
/// (`github.com/<user>/<repo>`), or one version (`github.com/<user>/<repo>@<v>`).
fn cache_clean(args: &[String]) -> Result<(), String> {
    reject_extra_args(args, "cache clean", &[], 1)?;
    let root = pkg::cache_root();
    match args.first() {
        Some(spec) => {
            let (path, version) = match spec.rsplit_once('@') {
                Some((p, v)) => (p, Some(v)),
                None => (spec.as_str(), None),
            };
            let gh = GithubPath::parse(path)
                .filter(|gh| gh.subpath.is_empty())
                .ok_or_else(|| format!("'{}' is not a 'github.com/<user>/<repo>' path", path))?;
            if let Some(v) = version {
                if !pkg::is_safe_ref(v) {
                    return Err(format!("'{}' is not a valid git tag or branch name", v));
                }
            }
            let user_dir = root.join(&gh.host).join(&gh.user);
            if !user_dir.exists() {
                println!("nothing cached for {}", spec);
                return Ok(());
            }
            let mut removed = 0;
            for name in dir_names(&user_dir)? {
                if cache_entry_matches(&name, &gh.repo, version) {
                    std::fs::remove_dir_all(user_dir.join(&name)).map_err(|e| e.to_string())?;
                    removed += 1;
                }
            }
            println!("removed {} cached version(s) of {}", removed, spec);
            Ok(())
        }
        None => {
            if !root.exists() {
                println!("cache is already empty ({})", root.display());
                return Ok(());
            }
            std::fs::remove_dir_all(&root).map_err(|e| e.to_string())?;
            println!("removed the package cache ({})", root.display());
            Ok(())
        }
    }
}

/// Whether the cache directory `name` holds `repo` (at `version`, when given).
/// Entries are `<repo>@<version>` or `<repo>@<version>~<commit>`.
fn cache_entry_matches(name: &str, repo: &str, version: Option<&str>) -> bool {
    let Some(rest) = name.strip_prefix(repo).and_then(|r| r.strip_prefix('@')) else {
        return false;
    };
    match version {
        None => true,
        Some(v) => {
            let encoded = pkg::encode_cache_version(v);
            rest == encoded
                || rest
                    .strip_prefix(encoded.as_str())
                    .is_some_and(|r| r.starts_with('~'))
        }
    }
}

/// The names of the immediate subdirectories of `dir`, ignoring files.
fn dir_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.path().is_dir() {
            if let Some(n) = entry.file_name().to_str() {
                names.push(n.to_string());
            }
        }
    }
    Ok(names)
}

fn cmd_fetch(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", fetch_usage());
        return Ok(());
    }
    reject_extra_args(args, "fetch", &["--help", "-h"], 1)?;
    let spec = args
        .first()
        .ok_or_else(|| "fetch needs a 'github.com/<user>/<repo>@<version>' argument".to_string())?;
    let (path, version) = spec
        .rsplit_once('@')
        .ok_or_else(|| format!("'{}' is missing an '@<version>' suffix", spec))?;
    let gh = GithubPath::parse(path)
        .filter(|gh| gh.subpath.is_empty())
        .ok_or_else(|| format!("'{}' is not a 'github.com/<user>/<repo>' path", path))?;
    if !pkg::is_safe_ref(version) {
        return Err(format!(
            "'{}' is not a valid git tag or branch name",
            version
        ));
    }
    let fetched = pkg::fetch(&gh.host, &gh.user, &gh.repo, version).map_err(|e| e.to_string())?;
    println!("{}", fetched.dir.display());
    Ok(())
}

/// Generate, complete, or verify `rv.lock` for the current package. An
/// existing lock that holds the whole dependency graph is verified against the
/// cache and stripped of entries rv.toml no longer reaches; otherwise the
/// graph is resolved and the lock rewritten. `--locked` only verifies.
fn cmd_lock(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", lock_usage());
        return Ok(());
    }
    let (project, args) = package_dir(args)?;
    reject_extra_args(&args, "lock", &["--help", "-h", "--locked"], 0)?;
    take_locked_flag(&args);
    let (outcome, report) =
        with_fetch_progress(|| ops::install(&project)).map_err(|e| e.to_string())?;
    match outcome {
        ops::InstallOutcome::Validated => {
            println!("rv.lock is up to date and verified");
            for line in report.outcome_lines.iter().skip(1) {
                println!("{}", line);
            }
        }
        ops::InstallOutcome::Resolved => println!(
            "Wrote {} with {} package(s)",
            LOCK_FILE_NAME, report.package_count
        ),
    }
    Ok(())
}

/// Strip a `--locked` flag from `args`, turning on locked mode when present.
fn take_locked_flag(args: &[String]) -> Vec<String> {
    let locked = args.iter().any(|a| a == "--locked");
    ops::set_locked(locked);
    args.iter().filter(|a| *a != "--locked").cloned().collect()
}

/// Print a command's outcome lines, mapping its error to a non-zero exit.
fn run(result: Result<Vec<String>, String>) -> ExitCode {
    match result {
        Ok(lines) => {
            for line in lines {
                println!("{}", line);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rvpm: {}", e);
            ExitCode::from(1)
        }
    }
}

/// Run `f` with a fetch observer installed, printing a live line per package
/// as it is fetched (downloaded or served from cache) and a one-line summary
/// afterward. Used by the commands that resolve or validate dependencies.
fn with_fetch_progress<T>(f: impl FnOnce() -> T) -> T {
    fetch_progress(false, f)
}

/// Like [`with_fetch_progress`], but silent unless something is downloaded,
/// so `rvpm run` does not wrap the program's output in cache lines.
fn with_quiet_fetch_progress<T>(f: impl FnOnce() -> T) -> T {
    fetch_progress(true, f)
}

fn fetch_progress<T>(quiet: bool, f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    let started = Instant::now();
    let downloaded = Arc::new(AtomicUsize::new(0));
    let cached = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(Mutex::new(None::<Instant>));

    let d = Arc::clone(&downloaded);
    let c = Arc::clone(&cached);
    let l = Arc::clone(&last);
    lock::set_fetch_observer(Some(Box::new(
        move |source: &str, version: &str, was_cached: bool| {
            *l.lock().unwrap() = Some(Instant::now());
            let status = if was_cached {
                c.fetch_add(1, Ordering::Relaxed);
                if quiet {
                    return;
                }
                "cached"
            } else {
                d.fetch_add(1, Ordering::Relaxed);
                "downloaded"
            };
            // Progress goes to stderr so it never mixes with a program's
            // stdout under `rvpm run`.
            eprintln!("  {:<10} {}@{}", status, source, version);
        },
    )));

    let result = f();
    lock::set_fetch_observer(None);

    let dn = downloaded.load(Ordering::Relaxed);
    let cn = cached.load(Ordering::Relaxed);
    if dn > 0 || (!quiet && cn > 0) {
        let secs = last
            .lock()
            .unwrap()
            .map(|t| t.duration_since(started).as_secs_f64())
            .unwrap_or(0.0);
        eprintln!(
            "  fetched in {:.2}s ({} downloaded, {} cached)",
            secs, dn, cn
        );
    }
    result
}

/// Split `-p/--package <name>` out of `args` and find the package a command
/// acts on the way build, run, and test do: the selected or enclosing
/// workspace member, or the nearest `rv.toml` above the current directory.
fn package_dir(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut requested: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let name = if a == "-p" || a == "--package" {
            i += 1;
            Some(
                args.get(i)
                    .cloned()
                    .ok_or_else(|| "-p/--package requires a package name".to_string())?,
            )
        } else {
            a.strip_prefix("--package=").map(str::to_string)
        };
        match name {
            Some(n) if n.is_empty() => return Err("--package requires a package name".to_string()),
            Some(n) => {
                if requested.replace(n).is_some() {
                    return Err("a package may be selected only once".to_string());
                }
            }
            None => rest.push(args[i].clone()),
        }
        i += 1;
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let dir = workspace::resolve_package(&cwd, requested.as_deref()).map_err(|e| e.to_string())?;
    Ok((dir, rest))
}

fn cmd_add(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![add_usage()]);
    }
    let (project, args) = package_dir(args)?;
    let args = &args[..];
    reject_extra_args(args, "add", &["--help", "-h"], 1)?;
    let spec = args
        .first()
        .ok_or_else(|| format!("add needs a package argument\n{}", add_usage()))?;
    let (path, version) = match spec.rsplit_once('@') {
        Some((p, v)) => (p, Some(v)),
        None => (spec.as_str(), None),
    };
    let mut lines = Vec::new();
    let resolved;
    let path = if GithubPath::parse(path).is_none() && !path.contains('/') {
        resolved = index_path(path)?;
        lines.push(format!("Using {} for `{}`", resolved, path));
        resolved.as_str()
    } else {
        path
    };
    let report =
        with_fetch_progress(|| ops::add(&project, path, version)).map_err(|e| e.to_string())?;
    lines.extend(report.outcome_lines);
    Ok(lines)
}

/// The repository path of the package the index lists as `name`, or an error
/// that suggests what to try instead.
fn index_path(name: &str) -> Result<String, String> {
    let index = pkg::index::load_index()?;
    if let Some(e) = pkg::index::find_by_name(&index, name) {
        return Ok(e.path.clone());
    }
    let mut msg = format!("no package named `{}` in the package index", name);
    let hints = pkg::index::suggestions(&index, name);
    match hints.as_slice() {
        [] => msg.push_str(
            "; run `rvpm search` to list packages, or pass a full github.com/<user>/<repo> path",
        ),
        [one] => msg.push_str(&format!("; did you mean `{}`?", one.path)),
        many => {
            msg.push_str("; did you mean one of these?");
            for e in many {
                msg.push_str(&format!("\n  {}  {}", e.path, e.description));
            }
        }
    }
    Err(msg)
}

/// List the index entries that match the query words.
fn cmd_search(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![search_usage()]);
    }
    reject_unknown_options(args, "search", &[])?;
    let index = pkg::index::load_index()?;
    let query = args.join(" ");
    let hits = pkg::index::search(&index, &query);
    if hits.is_empty() {
        return Ok(vec![format!(
            "No packages match `{}`. The standard library may cover it: https://martian56.github.io/raven/guide/standard-library/",
            query
        )]);
    }
    let width = hits.iter().map(|e| e.name.len()).max().unwrap_or(0);
    let mut lines = Vec::new();
    for e in &hits {
        lines.push(format!("{:width$}  {}", e.name, e.path));
        lines.push(format!("{:width$}  {}", "", e.description));
    }
    lines.push(String::new());
    lines.push("Add one with `rvpm add <name>`.".to_string());
    Ok(lines)
}

/// Remove a dependency from rv.toml and drop what only it needed from rv.lock.
fn cmd_remove(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![remove_usage()]);
    }
    let (project, args) = package_dir(args)?;
    reject_extra_args(&args, "remove", &[], 1)?;
    let spec = args
        .first()
        .ok_or_else(|| format!("remove needs a package argument\n{}", remove_usage()))?;
    let report = with_fetch_progress(|| ops::remove(&project, spec)).map_err(|e| e.to_string())?;
    Ok(report.outcome_lines)
}

/// Reject an unrecognized `-`-prefixed option for `cmd`, so a typo'd or unknown
/// flag is reported rather than silently ignored. `known` lists the options the
/// command accepts; positional arguments (which do not start with `-`) pass.
fn reject_unknown_options(args: &[String], cmd: &str, known: &[&str]) -> Result<(), String> {
    for a in args {
        if a.starts_with('-') && a != "-" && !known.contains(&a.as_str()) {
            return Err(format!(
                "unknown option `{}` for `rvpm {}`; run `rvpm {} --help`",
                a, cmd, cmd
            ));
        }
    }
    Ok(())
}

/// Reject arguments a command does not accept: an unknown flag (via
/// [`reject_unknown_options`]) and any positional argument beyond
/// `max_positionals`. A positional is an argument that does not start with `-`.
/// This keeps a typo (`rvpm new app extr` or `rvpm lock --typo`) from looking
/// like a success instead of silently ignoring the extra word.
fn reject_extra_args(
    args: &[String],
    cmd: &str,
    known: &[&str],
    max_positionals: usize,
) -> Result<(), String> {
    reject_unknown_options(args, cmd, known)?;
    let positionals = args.iter().filter(|a| !a.starts_with('-')).count();
    if positionals > max_positionals {
        return Err(format!(
            "`rvpm {}` takes at most {} positional argument(s), but {} were given; run `rvpm {} --help`",
            cmd, max_positionals, positionals, cmd
        ));
    }
    Ok(())
}

/// Re-resolve rv.toml against rv.lock and fill the cache, validating an
/// existing lock or writing a fresh one.
fn cmd_install(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![install_usage()]);
    }
    let (project, args) = package_dir(args)?;
    reject_extra_args(&args, "install", &["--help", "-h", "--locked"], 0)?;
    take_locked_flag(&args);
    let (_outcome, report) =
        with_fetch_progress(|| ops::install(&project)).map_err(|e| e.to_string())?;
    Ok(report.outcome_lines)
}

/// Re-resolve rv.toml and rewrite rv.lock, for one named package or all.
fn cmd_update(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![update_usage()]);
    }
    let (project, args) = package_dir(args)?;
    reject_extra_args(&args, "update", &["--help", "-h"], 1)?;
    let package = args.first().map(String::as_str);
    let report =
        with_fetch_progress(|| ops::update(&project, package)).map_err(|e| e.to_string())?;
    Ok(report.outcome_lines)
}

/// Build the package in the current directory: ensure dependencies are
/// installed, then compile `src/main.rv` to `target/raven-out/<name>`.
fn cmd_build(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![build_usage()]);
    }
    let args = take_locked_flag(args);
    let selection = parse_package_selection(&args, "build", true)?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    if selection.all {
        let workspace = Workspace::discover(&cwd)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no workspace root found from '{}'", cwd.display()))?;
        let mut lines = Vec::new();
        for member in workspace.members() {
            let report = with_fetch_progress(|| ops::build(&member.root))
                .map_err(|e| format!("package '{}': {}", member.name, e))?;
            lines.extend(report.outcome_lines);
        }
        return Ok(lines);
    }
    let project = workspace::resolve_package(&cwd, selection.package.as_deref())
        .map_err(|e| e.to_string())?;
    let report = with_fetch_progress(|| ops::build(&project)).map_err(|e| e.to_string())?;
    Ok(report.outcome_lines)
}

/// Build the application, then package it into distributable artifacts
/// (archives, deb, rpm, msi, Inno Setup) per the manifest's `[dist]`
/// section and any command-line overrides.
fn cmd_dist(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![dist_usage()]);
    }
    let (project, args) = package_dir(args)?;
    let args = &args[..];
    let mut opts = ops::dist::DistOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| {
                    "--target needs a value, for example --target deb,zip".to_string()
                })?;
                for t in value.split(',') {
                    let t = t.trim();
                    if t.is_empty() {
                        continue;
                    }
                    if !raven::manifest::DIST_TARGETS.contains(&t) {
                        return Err(format!(
                            "'{}' is not a dist target; use any of {}",
                            t,
                            raven::manifest::DIST_TARGETS.join(", ")
                        ));
                    }
                    opts.targets.push(t.to_string());
                }
            }
            "--out-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--out-dir needs a directory".to_string())?;
                opts.out_dir = Some(value.clone());
            }
            other => {
                return Err(format!(
                    "unknown argument '{}' for `rvpm dist`; run `rvpm dist --help`",
                    other
                ));
            }
        }
        i += 1;
    }
    let report =
        with_fetch_progress(|| ops::dist::dist(&project, opts)).map_err(|e| e.to_string())?;
    Ok(report.outcome_lines)
}

/// Build the package then run the produced binary, forwarding any args
/// after `run` to the program and exiting with its code.
fn cmd_run(args: &[String]) -> ExitCode {
    let sep = args.iter().position(|a| a == "--");
    let before = sep.map(|i| &args[..i]).unwrap_or(args);
    let after = sep.map(|i| &args[i + 1..]);
    // `--locked` is rvpm's only while it leads the arguments; after the
    // package selection or a program argument it belongs to the program.
    let locked_flag = before.first().map(String::as_str) == Some("--locked");
    ops::set_locked(locked_flag);
    let before = if locked_flag { &before[1..] } else { before };
    let rvpm_wants_help = before
        .first()
        .map(|arg| arg == "--help" || arg == "-h")
        .unwrap_or(false);
    if rvpm_wants_help {
        println!("{}", run_usage());
        return ExitCode::SUCCESS;
    }

    let mut requested = None;
    let mut consumed = 0usize;
    if before.first().map(String::as_str) == Some("-p")
        || before.first().map(String::as_str) == Some("--package")
    {
        let Some(name) = before.get(1) else {
            eprintln!("rvpm: -p/--package requires a package name");
            return ExitCode::from(1);
        };
        requested = Some(name.clone());
        consumed = 2;
    } else if let Some(name) = before
        .first()
        .and_then(|arg| arg.strip_prefix("--package="))
    {
        if name.is_empty() {
            eprintln!("rvpm: --package requires a package name");
            return ExitCode::from(1);
        }
        requested = Some(name.to_string());
        consumed = 1;
    }
    let remaining = &before[consumed..];

    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
    };
    let discovered = match Workspace::discover(&cwd) {
        Ok(workspace) => workspace,
        Err(e) => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
    };
    let registered = if requested.is_none() {
        discovered
            .as_ref()
            .and_then(|workspace| remaining.first().and_then(|name| workspace.command(name)))
    } else {
        None
    };
    let (project, prog_args) =
        if let (Some(workspace), Some(command)) = (discovered.as_ref(), registered) {
            let member = match workspace.member(&command.package) {
                Ok(member) => member,
                Err(e) => {
                    eprintln!("rvpm: {}", e);
                    return ExitCode::from(1);
                }
            };
            let mut command_args = command.args.clone();
            command_args.extend_from_slice(&remaining[1..]);
            if let Some(forwarded) = after {
                command_args.extend_from_slice(forwarded);
            }
            (member.root.clone(), command_args)
        } else {
            let project = match workspace::resolve_package(&cwd, requested.as_deref()) {
                Ok(project) => project,
                Err(e) => {
                    eprintln!("rvpm: {}", e);
                    return ExitCode::from(1);
                }
            };
            let mut program_args = remaining.to_vec();
            if let Some(forwarded) = after {
                program_args.extend_from_slice(forwarded);
            }
            (project, program_args)
        };
    match with_quiet_fetch_progress(|| ops::run_package(&project, &prog_args)) {
        Ok(status) => {
            if let Some(msg) = crash_description(&status) {
                eprintln!("rvpm: the program crashed: {msg}");
            }
            ExitCode::from(exit_byte(&status))
        }
        Err(e) => {
            eprintln!("rvpm: {}", e);
            ExitCode::from(1)
        }
    }
}

/// Discover and run the package's `fun test_*()` tests, printing per-test
/// results and a summary. Exits non-zero if any test fails.
fn cmd_test(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", test_usage());
        return ExitCode::SUCCESS;
    }
    let owned = take_locked_flag(args);
    let args = &owned[..];
    let mut filter: Option<String> = None;
    let mut opts = ops::TestOptions::default();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--nocapture" {
            opts.nocapture = true;
            i += 1;
            continue;
        }
        if a == "--timeout" {
            let secs = args.get(i + 1).and_then(|v| v.parse::<f64>().ok());
            match secs {
                Some(secs) if secs > 0.0 && secs.is_finite() => {
                    opts.timeout = std::time::Duration::from_secs_f64(secs);
                }
                _ => {
                    eprintln!("rvpm: --timeout needs a positive number of seconds");
                    return ExitCode::from(1);
                }
            }
            i += 2;
            continue;
        }
        if a == "-p" || a == "--package" {
            rest.push(a.clone());
            if let Some(v) = args.get(i + 1) {
                rest.push(v.clone());
            }
            i += 2;
            continue;
        }
        if !a.starts_with('-') && filter.is_none() {
            filter = Some(a.clone());
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    let args = &rest[..];
    opts.filter = filter;
    let selection = match parse_package_selection(args, "test", true) {
        Ok(selection) => selection,
        Err(e) => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
    };
    if selection.all {
        let workspace = match Workspace::discover(&cwd) {
            Ok(Some(workspace)) => workspace,
            Ok(None) => {
                eprintln!("rvpm: no workspace root found from '{}'", cwd.display());
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln!("rvpm: {}", e);
                return ExitCode::from(1);
            }
        };
        let mut failed = 0usize;
        for member in workspace.members() {
            println!("package {}", member.name);
            match ops::test(&member.root, &opts) {
                Ok(report) => {
                    failed += report.failed;
                    for line in report.outcome_lines {
                        println!("{}", line);
                    }
                }
                Err(e) => {
                    eprintln!("rvpm: package '{}': {}", member.name, e);
                    failed += 1;
                }
            }
        }
        return if failed == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }
    let project = match workspace::resolve_package(&cwd, selection.package.as_deref()) {
        Ok(project) => project,
        Err(e) => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
    };
    match ops::test(&project, &opts) {
        Ok(report) => {
            for line in &report.outcome_lines {
                println!("{}", line);
            }
            if report.failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("rvpm: {}", e);
            ExitCode::from(1)
        }
    }
}

#[derive(Debug, Default)]
struct PackageSelection {
    package: Option<String>,
    all: bool,
}

fn parse_package_selection(
    args: &[String],
    command: &str,
    allow_all: bool,
) -> Result<PackageSelection, String> {
    let mut selection = PackageSelection::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" | "--package" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or_else(|| "-p/--package requires a package name".to_string())?;
                if selection.package.replace(name.clone()).is_some() {
                    return Err("a package may be selected only once".to_string());
                }
            }
            "--workspace" if allow_all => selection.all = true,
            value if value.starts_with("--package=") => {
                let name = value.trim_start_matches("--package=");
                if name.is_empty() {
                    return Err("--package requires a package name".to_string());
                }
                if selection.package.replace(name.to_string()).is_some() {
                    return Err("a package may be selected only once".to_string());
                }
            }
            other => {
                return Err(format!(
                    "unknown argument '{}' for `rvpm {}`; run `rvpm {} --help`",
                    other, command, command
                ));
            }
        }
        i += 1;
    }
    if selection.all && selection.package.is_some() {
        return Err("--workspace cannot be combined with -p/--package".to_string());
    }
    Ok(selection)
}

/// Remove the `target` directory of the selected package, or of every
/// workspace member with `--workspace`. `--doc` removes only `target/doc`.
fn cmd_clean(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![clean_usage()]);
    }
    let mut doc_only = false;
    let mut dry_run = false;
    let mut rest = Vec::new();
    for a in args {
        match a.as_str() {
            "--doc" => doc_only = true,
            "--dry-run" | "-n" => dry_run = true,
            _ => rest.push(a.clone()),
        }
    }
    let selection = parse_package_selection(&rest, "clean", true)?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let workspace = Workspace::discover(&cwd).map_err(|e| e.to_string())?;
    let mut packages = Vec::new();
    if let Some(ws) = &workspace {
        packages.push(ws.root().to_path_buf());
        packages.extend(ws.members().iter().map(|m| m.root.clone()));
    }
    let dirs = if selection.all {
        if workspace.is_none() {
            return Err(format!("no workspace root found from '{}'", cwd.display()));
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in &packages {
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        dirs
    } else {
        vec![
            workspace::resolve_package(&cwd, selection.package.as_deref())
                .map_err(|e| e.to_string())?,
        ]
    };
    let mut targets = Vec::new();
    for dir in &dirs {
        let target = dir.join("target");
        let Some(meta) = existing_metadata(&target)? else {
            continue;
        };
        let (target, meta) = if doc_only {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to clean {}: it is a symlink",
                    target.display()
                ));
            }
            let doc = target.join("doc");
            let Some(meta) = existing_metadata(&doc)? else {
                continue;
            };
            (doc, meta)
        } else {
            (target, meta)
        };
        if let Some(nested) = packages
            .iter()
            .find(|p| *p != dir && p.starts_with(&target))
        {
            return Err(format!(
                "refusing to remove {}: package {} lies inside it",
                target.display(),
                nested.display()
            ));
        }
        let size = if meta.file_type().is_symlink() {
            0
        } else {
            tree_size(&target).map_err(|e| format!("could not read {}: {}", target.display(), e))?
        };
        targets.push((target, meta, size));
    }
    let mut lines = Vec::new();
    let mut total = 0u64;
    for (target, meta, size) in targets {
        if !dry_run {
            let removed = if meta.is_dir() {
                std::fs::remove_dir_all(&target)
            } else {
                std::fs::remove_file(&target).or_else(|e| {
                    if meta.file_type().is_symlink() {
                        std::fs::remove_dir(&target)
                    } else {
                        Err(e)
                    }
                })
            };
            if let Err(e) = removed {
                for line in &lines {
                    println!("{}", line);
                }
                return Err(format!("could not remove {}: {}", target.display(), e));
            }
        }
        total += size;
        lines.push(format!(
            "{} {} ({})",
            if dry_run { "Would remove" } else { "Removed" },
            target.display(),
            human_size(size)
        ));
    }
    if lines.is_empty() {
        lines.push("Nothing to clean".to_string());
    } else if lines.len() > 1 {
        lines.push(format!(
            "{} {} in total",
            if dry_run { "Would free" } else { "Freed" },
            human_size(total)
        ));
    }
    Ok(lines)
}

/// The metadata of `path` without following a final symlink, or `None` when
/// it does not exist.
fn existing_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

/// The total size of the files under `path`, without following symlinks.
fn tree_size(path: &Path) -> std::io::Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        total += tree_size(&entry?.path())?;
    }
    Ok(total)
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.1} {}", value, UNITS[unit])
}

fn cmd_workspace(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(vec![workspace_usage()]);
    }
    let subcommand = args.first().map(String::as_str).unwrap_or("list");
    if subcommand != "list" || args.len() > 1 {
        return Err(format!(
            "unknown workspace subcommand '{}'; run `rvpm workspace --help`",
            subcommand
        ));
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let workspace = Workspace::discover(&cwd)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no workspace root found from '{}'", cwd.display()))?;
    let mut lines = vec![format!("Workspace {}", workspace.root().display())];
    for member in workspace.members() {
        lines.push(format!("  {}  {}", member.name, member.root.display()));
    }
    if !workspace.commands().is_empty() {
        lines.push("Commands".to_string());
        for (name, command) in workspace.commands() {
            lines.push(format!("  {}  package {}", name, command.package));
        }
    }
    Ok(lines)
}

/// Generate Markdown API docs from the package sources into `target/doc`.
fn cmd_doc(args: &[String]) -> Result<Vec<String>, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(vec![doc_usage()]);
    }
    let open = args.iter().any(|a| a == "--open");
    let html = open || args.iter().any(|a| a == "--html");
    let report = if args.iter().any(|a| a == "--std") {
        reject_extra_args(args, "doc", &["--std", "--html", "--open"], 0)?;
        let dir = pkg::cache_root()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(pkg::cache_root)
            .join("doc")
            .join(format!("std-{}", env!("CARGO_PKG_VERSION")));
        raven::doc::generate_std(&dir).map_err(|e| e.to_string())?
    } else {
        let (project, args) = package_dir(args)?;
        reject_extra_args(&args, "doc", &["--help", "-h", "--html", "--open"], 0)?;
        let format = if html {
            raven::doc::DocFormat::Html
        } else {
            raven::doc::DocFormat::Markdown
        };
        raven::doc::generate_as(&project, format).map_err(|e| e.to_string())?
    };
    if open {
        open_in_browser(&report.output)?;
    }
    Ok(report.outcome_lines)
}

/// Open `path` with the system's default program for it.
fn open_in_browser(path: &Path) -> Result<(), String> {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    cmd.arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot open {}: {}", path.display(), e))
}

/// Format Raven sources in place, or check formatting with `--check`.
///
/// With no path arguments, formats every `.rv` file under the project
/// `src/` directory. With `--check`, no file is written: the command lists
/// files that are not canonically formatted and exits non-zero if any are.
fn cmd_fmt(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", fmt_usage());
        return ExitCode::SUCCESS;
    }
    if let Err(e) = reject_unknown_options(
        args,
        "fmt",
        &[
            "--help",
            "-h",
            "--check",
            "--write",
            "-w",
            "-p",
            "--package",
        ],
    ) {
        eprintln!("rvpm: {}", e);
        return ExitCode::from(1);
    }
    let check = args.iter().any(|a| a == "--check");
    if check && args.iter().any(|a| a == "--write" || a == "-w") {
        eprintln!("rvpm: --write and --check cannot be combined");
        return ExitCode::from(1);
    }
    let selects_package = args.iter().any(|a| a == "-p" || a == "--package");
    let (project, rest) = match package_dir(args) {
        Ok((dir, rest)) => (Some(dir), rest),
        Err(e) if selects_package => {
            eprintln!("rvpm: {}", e);
            return ExitCode::from(1);
        }
        // Explicit paths can be formatted outside any package.
        Err(_) => (None, args.to_vec()),
    };
    let paths: Vec<&String> = rest.iter().filter(|a| !a.starts_with('-')).collect();

    let files = if paths.is_empty() {
        // Outside any package, format the current directory.
        let root = project.as_deref().unwrap_or(Path::new("."));
        match collect_package_rv_files(root) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("rvpm: {}", e);
                return ExitCode::from(1);
            }
        }
    } else {
        let mut acc = Vec::new();
        for p in &paths {
            let path = PathBuf::from(p);
            if path.is_dir() {
                match collect_rv_files(path) {
                    Ok(mut f) => acc.append(&mut f),
                    Err(e) => {
                        eprintln!("rvpm: {}", e);
                        return ExitCode::from(1);
                    }
                }
            } else {
                acc.push(path);
            }
        }
        acc
    };

    if files.is_empty() {
        eprintln!("rvpm: no .rv files to format");
        return ExitCode::from(1);
    }

    // Honor `[fmt].indent_width` and `[fmt].wrap_width` from the project
    // manifest when there is one; fall back to the defaults outside a project.
    let (indent_width, wrap_width) = project
        .as_ref()
        .and_then(|p| Manifest::load(p.join("rv.toml")).ok())
        .map(|m| (m.fmt.indent_width, m.fmt.wrap_width))
        .unwrap_or((
            raven::manifest::DEFAULT_INDENT_WIDTH,
            raven::format::DEFAULT_WRAP_WIDTH,
        ));

    let mut changed: Vec<PathBuf> = Vec::new();
    let mut errored = false;
    for path in &files {
        let src = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("rvpm: {}: {}", path.display(), e);
                errored = true;
                continue;
            }
        };
        let formatted = match format_source_with_opts(&src, indent_width, wrap_width) {
            Ok(f) => f,
            Err(e) => {
                eprint!("{}", e.display(path, &src));
                errored = true;
                continue;
            }
        };
        // The formatter emits canonical LF newlines. In check-only mode,
        // accept an otherwise canonical CRLF working copy so Windows checkout
        // settings do not make every Raven source appear unformatted. Writing
        // mode still canonicalizes the file to LF as before.
        let is_formatted = if check {
            formatted == src.replace("\r\n", "\n")
        } else {
            formatted == src
        };
        if is_formatted {
            continue;
        }
        if check {
            changed.push(path.clone());
        } else if let Err(e) = std::fs::write(path, &formatted) {
            eprintln!("rvpm: {}: {}", path.display(), e);
            errored = true;
        } else {
            println!("formatted {}", path.display());
        }
    }

    if errored {
        return ExitCode::from(1);
    }
    if check {
        if changed.is_empty() {
            return ExitCode::SUCCESS;
        }
        eprintln!("The following files are not formatted:");
        for p in &changed {
            eprintln!("  {}", p.display());
        }
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Collect the `.rv` files to format by default: every `.rv` under the package
/// root, skipping the build output and hidden or VCS directories. This covers
/// an application (`src/main.rv`) and a library (`lib.rv` at the root) alike,
/// plus any test and example sources.
fn collect_package_rv_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    collect_rv_excluding(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_rv_excluding(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        // Do not follow a link out of the package (a symlink, or a Windows
        // junction): formatting a linked file would rewrite its target.
        if ops::is_link_entry(&entry) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name == "target" || name.starts_with('.') {
                continue;
            }
            collect_rv_excluding(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("rv") {
            out.push(path);
        }
    }
    Ok(())
}

fn collect_rv_files(dir: PathBuf) -> Result<Vec<PathBuf>, String> {
    if !dir.exists() {
        return Err(format!("'{}' does not exist", dir.display()));
    }
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let entries = std::fs::read_dir(&d).map_err(|e| format!("{}: {}", d.display(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            // Do not follow a link out of the requested tree (a symlink, or a
            // Windows junction).
            if ops::is_link_entry(&entry) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rv") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn init_usage() -> String {
    "Usage: rvpm init [name] [--lib]".to_string()
}

fn fetch_usage() -> String {
    "Usage: rvpm fetch <github.com/<user>/<repo>@<version>>".to_string()
}

fn lock_usage() -> String {
    "Usage: rvpm lock [--locked] [-p <package>]".to_string()
}

fn new_usage() -> String {
    "Usage: rvpm new <name> [--lib]".to_string()
}

fn cache_usage() -> String {
    "Usage: rvpm cache <dir | list | clean [github.com/<user>/<repo>[@<version>]]>".to_string()
}

fn fmt_usage() -> String {
    "Usage: rvpm fmt [--check | --write] [-p <package>] [paths...]".to_string()
}

fn build_usage() -> String {
    "Usage: rvpm build [--locked] [-p <package> | --workspace]".to_string()
}

fn dist_usage() -> String {
    [
        "Usage: rvpm dist [--target <t1,t2>] [--out-dir <dir>] [-p <package>]",
        "",
        "Build the application, then package it into distributable artifacts",
        "under target/dist. Targets: tar, zip, deb, rpm, msi, inno.",
        "",
        "Without --target, the manifest's [dist].targets applies; without a",
        "[dist] section, the host default does (zip on Windows, tar elsewhere).",
        "Metadata, extra files, and installer settings live in the optional",
        "[dist] section of rv.toml; see docs/specs/rvpm-dist.md.",
    ]
    .join("\n")
}

fn run_usage() -> String {
    "Usage: rvpm run [--locked] [-p <package>] [command | program arguments]".to_string()
}

fn test_usage() -> String {
    "Usage: rvpm test [NAME] [--timeout <secs>] [--nocapture] [--locked] [-p <package> | --workspace]

Runs `fun test_*` functions in `*_test.rv` files; with NAME, only tests whose name contains it.
Each test runs in its own process and is stopped after --timeout seconds (default 60).
Output of failing tests is shown; --nocapture shows it for passing tests too."
        .to_string()
}

fn clean_usage() -> String {
    "Usage: rvpm clean [--doc] [--dry-run] [-p <package> | --workspace]

Removes the package's target directory (build output, test binaries, docs).
--doc removes only target/doc. --dry-run lists what would be removed.
--workspace cleans the workspace root and every member. The shared package
cache is left alone; see `rvpm cache clean`."
        .to_string()
}

fn workspace_usage() -> String {
    "Usage: rvpm workspace [list]".to_string()
}

fn doc_usage() -> String {
    "Usage: rvpm doc [--html] [--open] [-p <package>]
       rvpm doc --std [--open]

Writes the package's API docs to target/doc/<name>.md, or with --html a site
at target/doc/<name>/index.html. --open opens the site in a browser (implies
--html). --std writes the standard library's docs instead, under the rvpm
home directory, for reading offline."
        .to_string()
}

fn add_usage() -> String {
    "Usage: rvpm add <name | github.com/<user>/<repo>>[@<version>] [-p <package>]

A bare name is looked up in the package index (see `rvpm search`)."
        .to_string()
}

fn search_usage() -> String {
    "Usage: rvpm search [words...]

Lists the packages in the index whose name, tags, or description match every
word; with no words, lists them all."
        .to_string()
}

fn remove_usage() -> String {
    "Usage: rvpm remove github.com/<user>/<repo> [-p <package>]".to_string()
}

/// The usage text for `rvpm help <command>`.
fn command_usage(cmd: &str) -> Option<String> {
    Some(match cmd {
        "init" => init_usage(),
        "new" => new_usage(),
        "add" => add_usage(),
        "search" => search_usage(),
        "remove" => remove_usage(),
        "install" => install_usage(),
        "update" => update_usage(),
        "build" => build_usage(),
        "dist" => dist_usage(),
        "run" => run_usage(),
        "test" => test_usage(),
        "doc" => doc_usage(),
        "clean" => clean_usage(),
        "fmt" => fmt_usage(),
        "fetch" => fetch_usage(),
        "lock" => lock_usage(),
        "cache" => cache_usage(),
        "workspace" => workspace_usage(),
        "version" => "Usage: rvpm version".to_string(),
        "help" => "Usage: rvpm help [command]".to_string(),
        _ => return None,
    })
}

fn install_usage() -> String {
    "Usage: rvpm install [--locked] [-p <package>]".to_string()
}

fn update_usage() -> String {
    "Usage: rvpm update [github.com/<user>/<repo>] [-p <package>]".to_string()
}

fn print_usage() {
    println!("rvpm: the Raven package manager");
    println!();
    println!("Usage:");
    println!("  rvpm <command> [arguments]");
    println!();
    println!("Commands:");
    println!("  init [name]    Scaffold a new package here (--lib for a library, lib.rv)");
    println!("  new <name>     Scaffold a new package in a fresh <name>/ directory (--lib)");
    println!("  add <pkg>      Add a dependency to rv.toml, then resolve and write rv.lock");
    println!("  search [words] Find packages in the package index");
    println!("  remove <pkg>   Remove a dependency from rv.toml and prune rv.lock");
    println!("  install        Resolve rv.toml against rv.lock and fill the cache");
    println!("  update [pkg]   Re-resolve rv.toml and rewrite rv.lock for one package or all");
    println!("  build          Compile src/main.rv to a binary, or type-check a lib.rv library");
    println!("  dist           Package the built application (tar, zip, deb, rpm, msi, inno)");
    println!("  run [args]     Build the application then run it, forwarding args");
    println!("  test [NAME]    Run fun test_*() tests in *_test.rv files (NAME filters)");
    println!("  doc            Generate API docs into target/doc (--html, --open, --std)");
    println!("  clean          Remove the target directory (--doc, --dry-run, --workspace)");
    println!("  fmt [paths]    Format .rv files in place (--check to verify only)");
    println!("  fetch <pkg>    Fetch 'github.com/<user>/<repo>@<version>' into the shared cache");
    println!("  lock           Generate or validate rv.lock for the current package");
    println!("  cache <sub>    Inspect or clear the shared package cache (dir/list/clean)");
    println!("  workspace      List workspace packages and registered commands");
    println!("  help [cmd]     Print this message, or one command's usage");
    println!("  version        Print the rvpm version (also --version, -V)");
    println!();
    println!("Package arguments use the 'github.com/<user>/<repo>' form ('add' also takes a");
    println!("name from 'rvpm search'). Commands act on");
    println!("the package around the current directory; -p <name> selects a workspace member.");
    println!("For 'add', append '@<version>' to pin a git tag or branch; without it");
    println!("the newest semver release tag is used.");
    println!("install, build, run, test, and lock accept --locked: fail instead of");
    println!("changing rv.lock (for CI).");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut d = std::env::temp_dir();
        d.push(format!(
            "rvpm-new-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).expect("create temp dir");
        d
    }

    #[test]
    fn reject_extra_args_catches_unknown_flags_and_extra_positionals() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Within the allowed flags and positional budget: accepted.
        assert!(reject_extra_args(&s(&["app", "--lib"]), "new", &["--lib"], 1).is_ok());
        assert!(reject_extra_args(&s(&[]), "lock", &[], 0).is_ok());
        // An unknown flag is rejected.
        assert!(reject_extra_args(&s(&["--typo"]), "new", &["--lib"], 1).is_err());
        // A positional beyond the budget is rejected (so a typo'd extra word
        // does not look like success).
        assert!(reject_extra_args(&s(&["a", "b"]), "new", &["--lib"], 1).is_err());
        assert!(reject_extra_args(&s(&["stray"]), "build", &[], 0).is_err());
    }

    #[test]
    fn new_target_must_stay_in_tree() {
        let cwd = temp_dir("cwd");
        // Ordinary relative targets are allowed.
        assert!(check_new_target_in_tree(&cwd, "app").is_ok());
        assert!(check_new_target_in_tree(&cwd, "path/to/app").is_ok());
        // A `..` escape and a Unix-style absolute/root path are rejected on
        // every platform.
        assert!(check_new_target_in_tree(&cwd, "../escape").is_err());
        assert!(check_new_target_in_tree(&cwd, "a/../b").is_err());
        assert!(check_new_target_in_tree(&cwd, "/etc/foo").is_err());
        // Drive and backslash-rooted paths are only parsed as such on Windows;
        // on Unix they are ordinary relative file names.
        #[cfg(windows)]
        {
            assert!(check_new_target_in_tree(&cwd, r"C:\tmp\app").is_err());
            assert!(check_new_target_in_tree(&cwd, "C:app").is_err());
            assert!(check_new_target_in_tree(&cwd, r"\rooted").is_err());
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[test]
    fn new_target_rejects_a_symlinked_component() {
        use std::os::unix::fs::symlink;
        let cwd = temp_dir("cwd");
        let outside = temp_dir("outside");
        // `link` inside the current directory points at an outside tree.
        symlink(&outside, cwd.join("link")).expect("create symlink");
        // A target under the symlink resolves outside the tree and is rejected,
        // even though every path component is lexically normal.
        assert!(check_new_target_in_tree(&cwd, "link/app").is_err());
        // A real (non-symlinked) nested target is still allowed.
        assert!(check_new_target_in_tree(&cwd, "real/app").is_ok());
        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
