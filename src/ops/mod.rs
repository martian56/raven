//! High-level rvpm operations: add, install, and update.
//!
//! These wire `raven::manifest`, `raven::pkg`, and `raven::lock` into the
//! workflows the `rvpm` binary exposes. The binary stays thin and calls
//! these functions; the logic lives here so it is unit-testable against an
//! explicit cache root (the `_in` variants) without the global
//! `RVPM_CACHE_DIR` environment variable.
//!
//! Constraint model: constraints in `rv.toml` are literal git refs today
//! (see `raven::lock`). `add` records the requested ref verbatim, and
//! `update` re-resolves the refs as written. Range-based selection is
//! future work.
//!
//! See `docs/guide/rvpm.md` for the command semantics.

use std::fmt;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use fs2::FileExt;
use sha2::{Digest, Sha256};

pub mod dist;

use crate::codegen::linker;
use crate::driver::{self, DriverError};
use crate::exit_status::crash_description;
use crate::lock::{self, LockError, LockFile, LOCK_FILE_NAME};
use crate::manifest::{Ffi, Manifest, ManifestError};
use crate::pkg;
use crate::resolve::{GithubPath, PackageContext};

/// The conventional manifest file name beside a lock.
pub const MANIFEST_FILE_NAME: &str = "rv.toml";

thread_local! {
    static LOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Require `rv.lock` to be present and current on this thread: install,
/// build, run, and test then fail instead of resolving or rewriting the lock
/// (`--locked`).
pub fn set_locked(locked: bool) {
    LOCKED.with(|l| l.set(locked));
}

fn locked() -> bool {
    LOCKED.with(|l| l.get())
}

/// An error produced by a high-level rvpm operation.
#[derive(Debug)]
pub enum OpError {
    /// A filesystem operation failed.
    Io {
        action: String,
        path: PathBuf,
        source: std::io::Error,
    },
    /// The package path argument was not a `github.com/<user>/<repo>` path.
    InvalidPath(String),
    /// Reading or parsing a manifest failed.
    Manifest(ManifestError),
    /// Editing `rv.toml` produced TOML that no longer parses.
    ManifestEdit(String),
    /// Resolving, locking, reading, or validating the lock failed.
    Lock(LockError),
    /// `update` named a package that is not a dependency in `rv.toml`.
    UnknownPackage(String),
    /// An `[ffi].sources` entry would read outside the package root.
    UnsafeFfiSource { base: PathBuf, source: String },
    /// Neither entry file (`src/main.rv` for an application nor `lib.rv` for a
    /// library) was found.
    MissingEntry(PathBuf),
    /// `run` was asked to execute a library, which produces no binary.
    NotRunnable,
    /// `dist` was asked to package a library, which produces no binary.
    NotPackageable,
    /// A packaging tool `dist` needs is not installed.
    DistTool { tool: String, hint: String },
    /// A packaging tool ran and reported failure.
    DistFailed { tool: String, detail: String },
    /// A `*_test.rv` file could not be lexed or parsed during test discovery.
    TestParse { file: PathBuf, message: String },
    /// Compiling or linking the package failed.
    Build(DriverError),
    /// Running the produced binary failed to launch.
    Run {
        binary: PathBuf,
        source: std::io::Error,
    },
    /// Looking up a package on its remote failed.
    Fetch(pkg::PkgError),
    /// `--locked` was given but `rv.lock` is missing or out of date.
    LockedOutOfDate(String),
    /// `add` named a repository already listed under a different letter case.
    CaseConflict { requested: String, existing: String },
    /// `add` was given a path inside a repository instead of the repository.
    SubpathDependency(String),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::Io {
                action,
                path,
                source,
            } => write!(f, "cannot {} '{}': {}", action, path.display(), source),
            OpError::InvalidPath(p) => {
                write!(f, "'{}' is not a 'github.com/<user>/<repo>' path", p)
            }
            OpError::Manifest(e) => write!(f, "{}", e),
            OpError::ManifestEdit(msg) => write!(f, "could not update rv.toml: {}", msg),
            OpError::Lock(e) => write!(f, "{}", e),
            OpError::UnknownPackage(p) => {
                write!(f, "'{}' is not a dependency in rv.toml", p)
            }
            OpError::UnsafeFfiSource { base, source } => write!(
                f,
                "invalid [ffi].sources entry '{}' under '{}': source paths must stay inside the package root",
                source,
                base.display()
            ),
            OpError::MissingEntry(p) => {
                let root = p.parent().and_then(|s| s.parent());
                match root {
                    Some(root) => write!(
                        f,
                        "no package entry in '{}': expected 'src/main.rv' (application) or 'lib.rv' (library)",
                        root.display()
                    ),
                    None => write!(
                        f,
                        "no package entry: expected 'src/main.rv' (application) or 'lib.rv' (library)"
                    ),
                }
            }
            OpError::NotRunnable => write!(
                f,
                "this package is a library (lib.rv) with no executable to run; use 'rvpm build' to type-check it"
            ),
            OpError::NotPackageable => write!(
                f,
                "this package is a library (lib.rv) with no executable to package; 'rvpm dist' packages applications (src/main.rv)"
            ),
            OpError::DistTool { tool, hint } => {
                write!(f, "'{}' is not installed; {}", tool, hint)
            }
            OpError::DistFailed { tool, detail } => write!(f, "{} failed: {}", tool, detail),
            OpError::TestParse { file, message } => {
                write!(f, "cannot read test file '{}': {}", file.display(), message)
            }
            OpError::Build(e) => write!(f, "{}", e),
            OpError::Run { binary, source } => {
                write!(f, "cannot run '{}': {}", binary.display(), source)
            }
            OpError::Fetch(e) => write!(f, "{}", e),
            OpError::LockedOutOfDate(why) => write!(
                f,
                "{} and --locked was given; run `rvpm lock` and commit rv.lock",
                why
            ),
            OpError::CaseConflict {
                requested,
                existing,
            } => write!(
                f,
                "'{}' is already a dependency as '{}' (GitHub paths ignore case); use that spelling",
                requested, existing
            ),
            OpError::SubpathDependency(path) => write!(
                f,
                "'{}' points inside a repository; add the repository itself (github.com/<user>/<repo>) and import the subpath in source",
                path
            ),
        }
    }
}

impl std::error::Error for OpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpError::Io { source, .. } => Some(source),
            OpError::Manifest(e) => Some(e),
            OpError::Lock(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ManifestError> for OpError {
    fn from(e: ManifestError) -> Self {
        OpError::Manifest(e)
    }
}

impl From<LockError> for OpError {
    fn from(e: LockError) -> Self {
        OpError::Lock(e)
    }
}

impl From<DriverError> for OpError {
    fn from(e: DriverError) -> Self {
        OpError::Build(e)
    }
}

/// What an `add` did to `rv.toml`, for reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddOutcome {
    /// The dependency was new and was appended.
    Added,
    /// The dependency already existed with a different version and was
    /// updated. Carries the previous constraint.
    Updated { previous: String },
    /// The dependency already existed at the same version; nothing changed.
    Unchanged,
}

/// The result of an `add`, install, or update for the binary to print.
#[derive(Debug, Clone)]
pub struct OpReport {
    pub outcome_lines: Vec<String>,
    pub package_count: usize,
}

/// Add a dependency to `rv.toml`, then resolve and write `rv.lock`, using
/// the default cache root. See [`add_in`].
pub fn add(project_dir: &Path, path: &str, version: Option<&str>) -> Result<OpReport, OpError> {
    add_in(project_dir, path, version, &pkg::cache_root())
}

/// Add (or update) a dependency in `rv.toml` under `project_dir`, then
/// re-resolve against `cache_root` and rewrite `rv.lock`.
///
/// `version` is the requested git ref (the part after `@`). When `None`, the
/// newest semver release tag on the remote is used. An existing entry with a
/// different version is updated, not duplicated, and the change is reported.
/// Nothing is written unless resolution succeeds.
pub fn add_in(
    project_dir: &Path,
    path: &str,
    version: Option<&str>,
    cache_root: &Path,
) -> Result<OpReport, OpError> {
    let gh = GithubPath::parse(path).ok_or_else(|| OpError::InvalidPath(path.to_string()))?;
    if !gh.subpath.is_empty() {
        return Err(OpError::SubpathDependency(path.to_string()));
    }
    let key = format!("github.com/{}/{}", gh.user, gh.repo);

    let manifest_path = project_dir.join(MANIFEST_FILE_NAME);
    let text = read_to_string(&manifest_path)?;
    let current = Manifest::from_toml_str(&text)?;
    if let Some(existing) = current
        .dependencies
        .iter()
        .find(|d| d.path != key && d.path.eq_ignore_ascii_case(&key))
    {
        return Err(OpError::CaseConflict {
            requested: key,
            existing: existing.path.clone(),
        });
    }

    let constraint = match version {
        Some(v) => v.to_string(),
        None => pkg::latest_tag(&gh.host, &gh.user, &gh.repo).map_err(OpError::Fetch)?,
    };
    let (new_text, outcome) = upsert_dependency(&text, &key, &constraint)?;

    // Guard: the edited text must still parse as a manifest.
    let manifest = Manifest::from_toml_str(&new_text)?;

    // Resolve and lock before writing anything to disk: if resolution or
    // fetching fails, rv.toml is left unchanged and no rv.lock is written, so a
    // failed `add` does not desync the manifest from the lock (#648).
    let lock_path = project_dir.join(LOCK_FILE_NAME);
    let previous = if lock_path.exists() {
        LockFile::load(&lock_path).ok()
    } else {
        None
    };
    let lock = lock::resolve_and_lock_pinned_in(&manifest, cache_root, previous.as_ref())?;
    write_file(&manifest_path, &new_text)?;
    lock.write(&lock_path)?;

    let mut lines = Vec::new();
    match &outcome {
        AddOutcome::Added => lines.push(format!("Added {} {}", key, constraint)),
        AddOutcome::Updated { previous } => lines.push(format!(
            "Updated {} from {} to {}",
            key, previous, constraint
        )),
        AddOutcome::Unchanged => {
            lines.push(format!("{} {} is already in rv.toml", key, constraint))
        }
    }
    lines.push(format!(
        "Wrote {} with {} package(s)",
        LOCK_FILE_NAME,
        lock.packages.len()
    ));
    Ok(OpReport {
        outcome_lines: lines,
        package_count: lock.packages.len(),
    })
}

/// Collect native link inputs from the project: its Windows icon resource and
/// the `[ffi]` sections of the project and its dependencies.
fn gather_native_link(
    project_dir: &Path,
    manifest: &Manifest,
    lock: &LockFile,
    cache_root: &Path,
    out_dir: &Path,
) -> Result<linker::NativeLink, OpError> {
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut libs: Vec<String> = Vec::new();
    let mut link_args: Vec<String> = Vec::new();

    // The project's own [ffi], resolved against the project root.
    collect_ffi(
        &manifest.ffi,
        project_dir,
        &mut sources,
        &mut libs,
        &mut link_args,
    )?;

    // Each dependency's [ffi], resolved against its cache directory, so a
    // package can bundle its own C and a consumer needs nothing installed.
    for entry in &lock.packages {
        let Some(dir) = entry.cache_dir(cache_root) else {
            continue;
        };
        let dep_manifest = dir.join(MANIFEST_FILE_NAME);
        if dep_manifest.exists() {
            if let Ok(dep) = Manifest::load(&dep_manifest) {
                // Linker inputs from a dependency run with the user's
                // privileges, so name them rather than pass them silently.
                if !dep.ffi.libs.is_empty() || !dep.ffi.link_args.is_empty() {
                    let mut inputs: Vec<String> =
                        dep.ffi.libs.iter().map(|l| format!("lib {}", l)).collect();
                    inputs.extend(dep.ffi.link_args.iter().cloned());
                    eprintln!(
                        "note: {} adds linker inputs: {}",
                        entry.source,
                        inputs.join(" ")
                    );
                }
                collect_ffi(&dep.ffi, &dir, &mut sources, &mut libs, &mut link_args)?;
            }
        }
    }
    let mut objects = if sources.is_empty() {
        Vec::new()
    } else {
        linker::compile_c_sources(&sources, out_dir).map_err(DriverError::from)?
    };
    if cfg!(windows) {
        if let Some(icon) = manifest
            .dist
            .as_ref()
            .map(|dist| dist.windows.icon.as_str())
            .filter(|icon| !icon.is_empty())
        {
            objects.push(
                linker::compile_windows_icon(&project_dir.join(icon), out_dir)
                    .map_err(DriverError::from)?,
            );
        }
    }
    Ok(linker::NativeLink {
        objects,
        libs,
        link_args,
        static_link: manifest.build.static_link,
    })
}

fn collect_ffi(
    ffi: &Ffi,
    base: &Path,
    sources: &mut Vec<PathBuf>,
    libs: &mut Vec<String>,
    link_args: &mut Vec<String>,
) -> Result<(), OpError> {
    for source in &ffi.sources {
        sources.push(checked_ffi_source(base, source)?);
    }
    libs.extend(ffi.libs.iter().cloned());
    link_args.extend(ffi.link_args.iter().cloned());
    Ok(())
}

fn checked_ffi_source(base: &Path, source: &str) -> Result<PathBuf, OpError> {
    let rel = Path::new(source);
    let escapes_lexically = rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if rel.is_absolute() || escapes_lexically {
        return Err(OpError::UnsafeFfiSource {
            base: base.to_path_buf(),
            source: source.to_string(),
        });
    }

    let candidate = base.join(rel);
    if candidate.exists() {
        let base_canon = base.canonicalize().map_err(|source| OpError::Io {
            action: "canonicalize package root".to_string(),
            path: base.to_path_buf(),
            source,
        })?;
        let candidate_canon = candidate.canonicalize().map_err(|source| OpError::Io {
            action: "canonicalize ffi source".to_string(),
            path: candidate.clone(),
            source,
        })?;
        if !candidate_canon.starts_with(&base_canon) {
            return Err(OpError::UnsafeFfiSource {
                base: base.to_path_buf(),
                source: source.to_string(),
            });
        }
        return Ok(candidate);
    }

    Ok(candidate)
}

/// What an install did, for reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// An existing lock covered the manifest and was validated.
    Validated,
    /// No usable lock was present; a fresh one was resolved and written.
    Resolved,
}

/// Re-resolve `rv.toml` against `rv.lock` and fill the cache, using the
/// default cache root. See [`install_in`].
pub fn install(project_dir: &Path) -> Result<(InstallOutcome, OpReport), OpError> {
    install_in(project_dir, &pkg::cache_root())
}

/// Install dependencies for the project under `project_dir` against
/// `cache_root`.
///
/// When `rv.lock` holds every package the manifest graph needs, each reached
/// entry is fetched and its tree hash verified (a mismatch aborts), and
/// entries the graph no longer reaches are dropped from the lock. When the
/// lock is missing or incomplete, a fresh lock is resolved, keeping the commits
/// of entries that are still wanted, and written. With `--locked` the lock is
/// never written: a missing, incomplete, or stale lock is an error.
pub fn install_in(
    project_dir: &Path,
    cache_root: &Path,
) -> Result<(InstallOutcome, OpReport), OpError> {
    let (outcome, report, _lock) = ensure_lock(project_dir, cache_root)?;
    Ok((outcome, report))
}

/// [`install_in`], also returning the lock the project builds against.
fn ensure_lock(
    project_dir: &Path,
    cache_root: &Path,
) -> Result<(InstallOutcome, OpReport, LockFile), OpError> {
    let manifest = Manifest::load(project_dir.join(MANIFEST_FILE_NAME))?;
    let lock_path = project_dir.join(LOCK_FILE_NAME);

    let existing = if lock_path.exists() {
        Some(LockFile::load(&lock_path)?)
    } else {
        None
    };
    if let Some(existing) = &existing {
        if let lock::LockCheck::Complete { lock, pruned } =
            lock::check_lock_in(existing, &manifest, cache_root)?
        {
            if pruned > 0 && locked() {
                return Err(OpError::LockedOutOfDate(format!(
                    "rv.lock lists {} package(s) that rv.toml no longer uses",
                    pruned
                )));
            }
            if lock.to_toml_string() != existing.to_toml_string() && !locked() {
                lock.write(&lock_path)?;
            }
            let count = lock.packages.len();
            let mut lines = vec![format!("Validated {} package(s) against rv.lock", count)];
            if pruned > 0 {
                lines.push(format!(
                    "Removed {} unused package(s) from {}",
                    pruned, LOCK_FILE_NAME
                ));
            }
            return Ok((
                InstallOutcome::Validated,
                OpReport {
                    outcome_lines: lines,
                    package_count: count,
                },
                lock,
            ));
        }
        if locked() {
            return Err(OpError::LockedOutOfDate(
                "rv.lock does not cover every dependency in rv.toml".to_string(),
            ));
        }
    } else if locked() {
        return Err(OpError::LockedOutOfDate("rv.lock is missing".to_string()));
    }

    let lock = lock::resolve_and_lock_pinned_in(&manifest, cache_root, existing.as_ref())?;
    lock.write(&lock_path)?;
    let count = lock.packages.len();
    Ok((
        InstallOutcome::Resolved,
        OpReport {
            outcome_lines: vec![format!(
                "Resolved {} package(s) and wrote {}",
                count, LOCK_FILE_NAME
            )],
            package_count: count,
        },
        lock,
    ))
}

/// Re-resolve and rewrite `rv.lock` for one package (or all), using the
/// default cache root. See [`update_in`].
pub fn update(project_dir: &Path, package: Option<&str>) -> Result<OpReport, OpError> {
    update_in(project_dir, package, &pkg::cache_root())
}

/// Update pinned versions in `rv.lock` by re-resolving `rv.toml` against
/// `cache_root`.
///
/// With no `package`, every ref is resolved again to the commit it names now
/// and the whole lock is rewritten. With a `package` path, only that
/// dependency's subgraph is refreshed while the rest of the lock keeps its
/// pins. An update also picks up a ref edited in `rv.toml`.
pub fn update_in(
    project_dir: &Path,
    package: Option<&str>,
    cache_root: &Path,
) -> Result<OpReport, OpError> {
    let manifest_path = project_dir.join(MANIFEST_FILE_NAME);
    let manifest = Manifest::load(&manifest_path)?;
    let lock_path = project_dir.join(LOCK_FILE_NAME);

    match package {
        None => {
            let full = lock::resolve_and_lock_in(&manifest, cache_root)?;
            full.write(&lock_path)?;
            Ok(OpReport {
                outcome_lines: vec![format!(
                    "Updated {} with {} package(s)",
                    LOCK_FILE_NAME,
                    full.packages.len()
                )],
                package_count: full.packages.len(),
            })
        }
        Some(path) => {
            let gh =
                GithubPath::parse(path).ok_or_else(|| OpError::InvalidPath(path.to_string()))?;
            let key = format!("github.com/{}/{}", gh.user, gh.repo);
            let Some(key) = manifest
                .dependencies
                .iter()
                .find(|d| d.path.eq_ignore_ascii_case(&key))
                .map(|d| d.path.clone())
            else {
                return Err(OpError::UnknownPackage(key));
            };

            // Re-resolve only the named dependency's subgraph, then merge its
            // fresh entries over a preserved copy of the existing lock.
            let single = single_dep_manifest(&manifest, &key);
            let refreshed = lock::resolve_and_lock_in(&single, cache_root)?;

            let mut pins = if lock_path.exists() {
                LockFile::load(&lock_path)?
            } else {
                refreshed.clone()
            };
            for entry in &refreshed.packages {
                pins.packages.retain(|p| p.source != entry.source);
                pins.packages.push(entry.clone());
            }
            // Walk the whole graph again with those pins: the rest of the lock
            // keeps its commits, and a package only the old version pulled in
            // is no longer reached, so it drops out.
            let merged = lock::resolve_and_lock_pinned_in(&manifest, cache_root, Some(&pins))?;
            merged.write(&lock_path)?;
            Ok(OpReport {
                outcome_lines: vec![format!("Updated {} in {}", key, LOCK_FILE_NAME)],
                package_count: refreshed.packages.len(),
            })
        }
    }
}

/// Remove a dependency from `rv.toml` and drop what only it needed from
/// `rv.lock`, using the default cache root. See [`remove_in`].
pub fn remove(project_dir: &Path, path: &str) -> Result<OpReport, OpError> {
    remove_in(project_dir, path, &pkg::cache_root())
}

/// Remove the dependency `path` (matched ignoring case) from `rv.toml` under
/// `project_dir`, then rewrite `rv.lock` without the packages nothing else
/// needs. Nothing is written if the lock cannot be brought up to date.
pub fn remove_in(project_dir: &Path, path: &str, cache_root: &Path) -> Result<OpReport, OpError> {
    use toml_edit::DocumentMut;

    let gh = GithubPath::parse(path).ok_or_else(|| OpError::InvalidPath(path.to_string()))?;
    let wanted = format!("github.com/{}/{}", gh.user, gh.repo);
    let manifest_path = project_dir.join(MANIFEST_FILE_NAME);
    let text = read_to_string(&manifest_path)?;
    let current = Manifest::from_toml_str(&text)?;
    let key = current
        .dependencies
        .iter()
        .find(|d| d.path.eq_ignore_ascii_case(&wanted))
        .map(|d| d.path.clone())
        .ok_or_else(|| OpError::UnknownPackage(wanted.clone()))?;

    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| OpError::ManifestEdit(e.to_string()))?;
    if let Some(deps) = doc
        .get_mut("dependencies")
        .and_then(|d| d.as_table_like_mut())
    {
        deps.remove(&key);
    }
    let new_text = doc.to_string();
    let manifest = Manifest::from_toml_str(&new_text)?;

    let lock_path = project_dir.join(LOCK_FILE_NAME);
    let existing = if lock_path.exists() {
        Some(LockFile::load(&lock_path)?)
    } else {
        None
    };
    let lock = match &existing {
        Some(existing) => match lock::check_lock_in(existing, &manifest, cache_root)? {
            lock::LockCheck::Complete { lock, .. } => lock,
            lock::LockCheck::Incomplete => {
                lock::resolve_and_lock_pinned_in(&manifest, cache_root, Some(existing))?
            }
        },
        None => lock::resolve_and_lock_in(&manifest, cache_root)?,
    };
    write_file(&manifest_path, &new_text)?;
    lock.write(&lock_path)?;
    Ok(OpReport {
        outcome_lines: vec![
            format!("Removed {}", key),
            format!(
                "Wrote {} with {} package(s)",
                LOCK_FILE_NAME,
                lock.packages.len()
            ),
        ],
        package_count: lock.packages.len(),
    })
}

/// The conventional application entry source, relative to the project root.
pub const ENTRY_FILE: &str = "src/main.rv";

/// The conventional library entry source, at the project root. This is the file
/// other projects load for `import "github.com/<user>/<repo>"`.
pub const LIB_ENTRY_FILE: &str = "lib.rv";

/// The output directory for a built package binary, relative to the
/// project root.
pub const OUTPUT_DIR: &str = "target/raven-out";

/// The result of a `build`: the produced binary (`None` for a library, which is
/// type-checked rather than compiled to a binary) and the lines to report.
#[derive(Debug, Clone)]
pub struct BuildReport {
    pub binary: Option<PathBuf>,
    pub outcome_lines: Vec<String>,
}

/// A package's entry: an application compiled to a binary, or a library that is
/// type-checked.
enum Entry {
    App(PathBuf),
    Lib(PathBuf),
}

/// Find the package entry. `src/main.rv` (an application) takes precedence over
/// `lib.rv` (a library) at the project root.
fn resolve_entry(project_dir: &Path) -> Option<Entry> {
    let app = project_dir.join(ENTRY_FILE);
    if app.is_file() {
        return Some(Entry::App(app));
    }
    let lib = project_dir.join(LIB_ENTRY_FILE);
    if lib.is_file() {
        return Some(Entry::Lib(lib));
    }
    None
}

/// Build the package under `project_dir`, using the default cache root.
/// See [`build_in`].
pub fn build(project_dir: &Path) -> Result<BuildReport, OpError> {
    build_in(project_dir, &pkg::cache_root())
}

/// Build the package under `project_dir` against `cache_root`.
///
/// Ensures dependencies are installed (resolving and writing `rv.lock` if
/// needed, or validating an existing lock against the cache), then loads
/// the lock to build a [`PackageContext`] so external (`github.com/...`)
/// imports resolve through the cache, compiles the entry file
/// (`src/main.rv`), and writes the binary to
/// `target/raven-out/<package-name>` (with `.exe` on Windows).
pub fn build_in(project_dir: &Path, cache_root: &Path) -> Result<BuildReport, OpError> {
    let manifest_path = project_dir.join(MANIFEST_FILE_NAME);
    let manifest = Manifest::load(&manifest_path)?;

    // Ensure the lock exists and the cache is populated: an up-to-date lock is
    // validated, otherwise a fresh one is resolved.
    let (_outcome, _report, lock) = ensure_lock(project_dir, cache_root)?;
    let ctx = PackageContext::new(cache_root.to_path_buf(), &lock);

    match resolve_entry(project_dir) {
        Some(Entry::App(entry)) => {
            let binary = output_binary_path(project_dir, &manifest.package.name);
            if let Some(parent) = binary.parent() {
                std::fs::create_dir_all(parent).map_err(|e| OpError::Io {
                    action: "create output directory".to_string(),
                    path: parent.to_path_buf(),
                    source: e,
                })?;
            }
            // Every builder and runner takes the same cross-process lock before
            // inspecting or replacing the binary/fingerprint pair. Holding it
            // through publication prevents concurrent builds from pairing one
            // executable with another build's fingerprint.
            let _build_lock = PackageBuildLock::acquire(&binary)?;
            let fingerprint = build_fingerprint(project_dir, &manifest, &lock)?;
            let fingerprint_path = fingerprint_path(&binary);
            if binary.is_file()
                && std::fs::read_to_string(&fingerprint_path)
                    .map(|saved| saved == fingerprint)
                    .unwrap_or(false)
            {
                return Ok(BuildReport {
                    outcome_lines: vec![format!(
                        "Reused {} at {}",
                        manifest.package.name,
                        binary.display()
                    )],
                    binary: Some(binary),
                });
            }
            // Gather native inputs to link: `[ffi]` code from the project and
            // its dependencies, plus the configured Windows icon resource.
            let ffi_dir = binary
                .parent()
                .map(|p| p.join("ffi"))
                .unwrap_or_else(|| PathBuf::from("ffi"));
            let native = gather_native_link(project_dir, &manifest, &lock, cache_root, &ffi_dir)?;
            driver::build_binary_native(&entry, &binary, Some(&ctx), &native)?;
            atomic_write(&fingerprint_path, fingerprint.as_bytes())?;
            Ok(BuildReport {
                outcome_lines: vec![format!(
                    "Compiled {} to {}",
                    manifest.package.name,
                    binary.display()
                )],
                binary: Some(binary),
            })
        }
        Some(Entry::Lib(entry)) => {
            // A library has no `main`, so it is type-checked, not linked.
            let source = std::fs::read_to_string(&entry).map_err(|e| OpError::Io {
                action: "read".to_string(),
                path: entry.clone(),
                source: e,
            })?;
            driver::check(&source, &entry, Some(&ctx))?;
            Ok(BuildReport {
                binary: None,
                outcome_lines: vec![format!(
                    "Checked library {} ({})",
                    manifest.package.name, LIB_ENTRY_FILE
                )],
            })
        }
        None => Err(OpError::MissingEntry(project_dir.join(ENTRY_FILE))),
    }
}

struct PackageBuildLock {
    _file: std::fs::File,
}

impl PackageBuildLock {
    fn acquire(binary: &Path) -> Result<PackageBuildLock, OpError> {
        let path = sidecar_path(binary, ".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|source| OpError::Io {
                action: "open package build lock".to_string(),
                path: path.clone(),
                source,
            })?;
        FileExt::lock_exclusive(&file).map_err(|source| OpError::Io {
            action: "lock package build".to_string(),
            path,
            source,
        })?;
        Ok(PackageBuildLock { _file: file })
    }
}

/// Hash every input that affects a package executable. Locked dependencies are
/// represented by their content hashes, while local package files are hashed
/// directly. The rvpm executable and runtime metadata invalidate cached output
/// after a compiler or runtime replacement.
fn build_fingerprint(
    project_dir: &Path,
    manifest: &Manifest,
    lock: &LockFile,
) -> Result<String, OpError> {
    let mut digest = Sha256::new();
    digest.update(b"raven-build-fingerprint-v1\0");
    digest.update(env!("CARGO_PKG_VERSION").as_bytes());
    digest.update(std::env::consts::OS.as_bytes());
    digest.update(std::env::consts::ARCH.as_bytes());

    let mut inputs = Vec::new();
    collect_package_inputs(project_dir, project_dir, &mut inputs)?;
    inputs.push(project_dir.join(MANIFEST_FILE_NAME));
    let lock_path = project_dir.join(LOCK_FILE_NAME);
    if lock_path.is_file() {
        inputs.push(lock_path);
    }
    for source in &manifest.ffi.sources {
        inputs.push(checked_ffi_source(project_dir, source)?);
    }
    if let Some(icon) = manifest
        .dist
        .as_ref()
        .map(|dist| dist.windows.icon.as_str())
        .filter(|icon| !icon.is_empty())
    {
        inputs.push(project_dir.join(icon));
    }
    inputs.sort();
    inputs.dedup();
    for path in inputs {
        let relative = path.strip_prefix(project_dir).unwrap_or(&path);
        digest.update(relative.to_string_lossy().as_bytes());
        digest.update([0]);
        let bytes = std::fs::read(&path).map_err(|source| OpError::Io {
            action: "read build input".to_string(),
            path: path.clone(),
            source,
        })?;
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    for package in &lock.packages {
        digest.update(package.source.as_bytes());
        digest.update([0]);
        digest.update(package.version.as_bytes());
        digest.update([0]);
        digest.update(package.commit.as_deref().unwrap_or("").as_bytes());
        digest.update([0]);
        digest.update(package.hash.as_bytes());
        digest.update([0]);
    }
    hash_tool_metadata(&mut digest, std::env::current_exe().ok().as_deref());
    let runtime = driver::locate_runtime_staticlib().ok();
    hash_tool_metadata(
        &mut digest,
        runtime.as_ref().map(|runtime| runtime.path.as_path()),
    );
    Ok(format!("sha256:{:x}", digest.finalize()))
}

fn collect_package_inputs(
    project_dir: &Path,
    directory: &Path,
    inputs: &mut Vec<PathBuf>,
) -> Result<(), OpError> {
    let entries = std::fs::read_dir(directory).map_err(|source| OpError::Io {
        action: "read package directory".to_string(),
        path: directory.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| OpError::Io {
            action: "read package directory".to_string(),
            path: directory.to_path_buf(),
            source,
        })?;
        if is_link_entry(&entry) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if path == project_dir.join("target") || entry.file_name() == ".git" {
                continue;
            }
            collect_package_inputs(project_dir, &path, inputs)?;
        } else if path.is_file() {
            inputs.push(path);
        }
    }
    Ok(())
}

fn hash_tool_metadata(digest: &mut Sha256, path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    digest.update(path.to_string_lossy().as_bytes());
    if let Ok(metadata) = path.metadata() {
        digest.update(metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified() {
            if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                digest.update(duration.as_nanos().to_le_bytes());
            }
        }
    }
}

fn fingerprint_path(binary: &Path) -> PathBuf {
    sidecar_path(binary, ".fingerprint")
}

fn sidecar_path(binary: &Path, suffix: &str) -> PathBuf {
    let mut name = binary.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), OpError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(format!(".tmp-{}-{}", std::process::id(), sequence));
    let temp = PathBuf::from(temp_name);
    let result = (|| -> Result<(), OpError> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|source| OpError::Io {
                action: "create temporary build fingerprint".to_string(),
                path: temp.clone(),
                source,
            })?;
        file.write_all(contents).map_err(|source| OpError::Io {
            action: "write temporary build fingerprint".to_string(),
            path: temp.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| OpError::Io {
            action: "sync temporary build fingerprint".to_string(),
            path: temp.clone(),
            source,
        })?;
        std::fs::rename(&temp, path).map_err(|source| OpError::Io {
            action: "publish build fingerprint".to_string(),
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Build the package then run the produced binary, forwarding `args` to it
/// and returning how it ended. Uses the default cache root.
pub fn run_package(
    project_dir: &Path,
    args: &[String],
) -> Result<std::process::ExitStatus, OpError> {
    run_package_in(project_dir, args, &pkg::cache_root())
}

/// Build the package under `project_dir` against `cache_root`, then run the
/// produced binary with `args`, returning how it ended.
pub fn run_package_in(
    project_dir: &Path,
    args: &[String],
    cache_root: &Path,
) -> Result<std::process::ExitStatus, OpError> {
    // A library has no executable; report that before building.
    if let Some(Entry::Lib(_)) = resolve_entry(project_dir) {
        return Err(OpError::NotRunnable);
    }
    let report = build_in(project_dir, cache_root)?;
    let binary = report.binary.ok_or(OpError::NotRunnable)?;
    std::process::Command::new(&binary)
        .args(args)
        .status()
        .map_err(|e| OpError::Run {
            binary: binary.clone(),
            source: e,
        })
}

/// The output binary path for a package: `target/raven-out/<name>` with
/// the platform executable extension.
fn output_binary_path(project_dir: &Path, name: &str) -> PathBuf {
    let mut p = OUTPUT_DIR
        .split('/')
        .fold(project_dir.to_path_buf(), |p, c| p.join(c));
    if cfg!(windows) {
        p.push(format!("{}.exe", name));
    } else {
        p.push(name);
    }
    p
}

/// The name of the compiled test-runner binary under `target/raven-out`.
const TEST_BINARY_NAME: &str = ".rvpm-test";

/// How long one test may run before it is stopped and reported as failed.
pub const DEFAULT_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What `rvpm test` runs and how.
#[derive(Debug, Clone)]
pub struct TestOptions {
    /// Run only tests whose name contains this.
    pub filter: Option<String>,
    /// Stop a test that runs longer than this.
    pub timeout: std::time::Duration,
    /// Show the output of passing tests too, not only failing ones.
    pub nocapture: bool,
}

impl Default for TestOptions {
    fn default() -> Self {
        TestOptions {
            filter: None,
            timeout: DEFAULT_TEST_TIMEOUT,
            nocapture: false,
        }
    }
}

/// The result of a `test` run.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub outcome_lines: Vec<String>,
}

/// Discover, compile, and run the package's tests under the default cache.
pub fn test(project_dir: &Path, opts: &TestOptions) -> Result<TestReport, OpError> {
    test_in(project_dir, &pkg::cache_root(), opts)
}

/// Run every `fun test_*()` found in the package's `*_test.rv` files. Each test
/// runs in its own process (a small generated dispatcher selects the test by
/// name) so a panic from a failed assertion fails only that test, not the run.
/// A test that outlives `opts.timeout` is stopped and fails. The output of a
/// failing test is shown under its result line.
pub fn test_in(
    project_dir: &Path,
    cache_root: &Path,
    opts: &TestOptions,
) -> Result<TestReport, OpError> {
    let manifest = Manifest::load(project_dir.join(MANIFEST_FILE_NAME))?;
    let (_outcome, _report, lock) = ensure_lock(project_dir, cache_root)?;
    let ctx = PackageContext::new(cache_root.to_path_buf(), &lock);

    // Each suite is (relative import path of the test file, its tests).
    let mut suites: Vec<(String, TestFile)> = Vec::new();
    for file in discover_test_files(project_dir)? {
        let mut found = test_functions_in(&file)?;
        if let Some(f) = &opts.filter {
            found.tests.retain(|n| n.contains(f.as_str()));
        }
        if !found.tests.is_empty() {
            suites.push((test_import_path(project_dir, &file), found));
        }
    }

    let total: usize = suites.iter().map(|s| s.1.tests.len()).sum();
    let mut lines = vec![format!(
        "running {} test{}",
        total,
        if total == 1 { "" } else { "s" }
    )];
    if total == 0 {
        lines.push("no tests found (looked for `fun test_*` in `*_test.rv` files)".to_string());
        return Ok(TestReport {
            passed: 0,
            failed: 0,
            skipped: 0,
            outcome_lines: lines,
        });
    }

    // A per-process unique name in the project root (where relative imports
    // resolve), so a test run never overwrites or deletes a user file that
    // happens to be named `.rvpm-test-main.rv`; only the file we create here is
    // removed below.
    let main_path = project_dir.join(format!(".rvpm-test-main-{}.rv", std::process::id()));
    let binary = output_binary_path(project_dir, TEST_BINARY_NAME);
    if let Some(parent) = binary.parent() {
        std::fs::create_dir_all(parent).map_err(|e| OpError::Io {
            action: "create output directory".to_string(),
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    // Two concurrent `rvpm test` runs share the test binary, so they take the
    // same lock builds use and run one after the other.
    let _build_lock = PackageBuildLock::acquire(&binary)?;

    // Native code from the package's (and its dependencies') `[ffi]`, so a
    // package can test its own FFI bindings. Compiled once and reused per suite.
    let ffi_dir = binary
        .parent()
        .map(|p| p.join("ffi"))
        .unwrap_or_else(|| PathBuf::from("ffi"));
    let native = gather_native_link(project_dir, &manifest, &lock, cache_root, &ffi_dir)?;

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    // Compile one dispatcher per file, then run each of its tests in isolation.
    // The closure lets the generated entry be removed whether the run succeeds
    // or fails.
    let run = (|| -> Result<(), OpError> {
        for (import, found) in &suites {
            std::fs::write(&main_path, generate_test_dispatcher(import, found)).map_err(|e| {
                OpError::Io {
                    action: "write".to_string(),
                    path: main_path.clone(),
                    source: e,
                }
            })?;
            driver::build_binary_native(&main_path, &binary, Some(&ctx), &native)?;
            for name in &found.tests {
                let outcome = run_one_test(&binary, name, opts.timeout)?;
                let ok = !outcome.timed_out && outcome.status.is_some_and(|s| s.success());
                let skip = skip_reason(outcome.status.as_ref(), &outcome.stdout);
                if let Some(reason) = skip {
                    skipped += 1;
                    lines.push(format!("  skip {} ({})", name, reason));
                    continue;
                }
                if ok {
                    passed += 1;
                    lines.push(format!("  ok   {}", name));
                } else {
                    failed += 1;
                    let why = if outcome.timed_out {
                        format!("timed out after {}s", opts.timeout.as_secs_f64())
                    } else {
                        match outcome.status.as_ref().and_then(crash_description) {
                            Some(crash) => format!("crashed: {}", crash),
                            None => match outcome.status.and_then(|s| s.code()) {
                                Some(code) => format!("exit code {}", code),
                                None => "failed".to_string(),
                            },
                        }
                    };
                    lines.push(format!("  FAIL {} ({})", name, why));
                }
                if !ok || opts.nocapture {
                    for stream in [&outcome.stdout, &outcome.stderr] {
                        let text = String::from_utf8_lossy(stream);
                        for line in text.lines() {
                            lines.push(format!("       | {}", line));
                        }
                    }
                }
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&main_path);
    run?;

    let mut summary = format!(
        "test result: {}. {} passed; {} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        passed,
        failed
    );
    if skipped > 0 {
        summary.push_str(&format!("; {} skipped", skipped));
    }
    lines.push(summary);
    Ok(TestReport {
        passed,
        failed,
        skipped,
        outcome_lines: lines,
    })
}

/// The panic message `std.test.skip(reason)` raises, before the reason.
const SKIP_PANIC: &str = "raven-test-skip: ";
/// The line the dispatcher prints, followed by the reason, when the test
/// itself ended on that panic.
const SKIP_LINE: &str = "rvpm-skip: ";
/// The dispatcher's exit code for a skipped test.
const SKIP_EXIT: i32 = 77;

/// The reason a test was skipped: the dispatcher exited with SKIP_EXIT after
/// catching the test's skip panic. A test that only prints or quotes the
/// marker text still fails.
fn skip_reason(status: Option<&std::process::ExitStatus>, stdout: &[u8]) -> Option<String> {
    if status.and_then(|s| s.code()) != Some(SKIP_EXIT) {
        return None;
    }
    let text = String::from_utf8_lossy(stdout);
    let line = text.lines().rev().find_map(|l| l.strip_prefix(SKIP_LINE))?;
    Some(line.trim().to_string())
}

struct TestOutcome {
    /// `None` when the test was stopped for running too long.
    status: Option<std::process::ExitStatus>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run one test in its own process, capturing its output and stopping it
/// after `timeout`.
fn run_one_test(
    binary: &Path,
    name: &str,
    timeout: std::time::Duration,
) -> Result<TestOutcome, OpError> {
    use std::io::Read;
    use std::process::Stdio;

    let spawn_err = |e| OpError::Run {
        binary: binary.to_path_buf(),
        source: e,
    };
    let mut child = std::process::Command::new(binary)
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_err)?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );

    let deadline = std::time::Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(spawn_err)? {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    Ok(TestOutcome {
        status,
        timed_out,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// Whether a directory entry is a link that a package source walk must not
/// follow: a symlink on any platform, or, on Windows, a directory junction or
/// other reparse point (which `FileType::is_symlink` does not report, since a
/// junction uses a different reparse tag). Skipping these keeps `rvpm doc`,
/// `fmt`, and `test` from reading, rewriting, or running code outside the
/// project tree. An entry whose type cannot be read is treated as a link, so it
/// is skipped rather than followed.
pub fn is_link_entry(entry: &std::fs::DirEntry) -> bool {
    let Ok(ftype) = entry.file_type() else {
        return true;
    };
    if ftype.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT marks a junction or other reparse point.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            return meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        }
    }
    false
}

/// Collect every `*_test.rv` file under `project_dir`, skipping the build
/// output and hidden or VCS directories.
fn discover_test_files(project_dir: &Path) -> Result<Vec<PathBuf>, OpError> {
    let mut out = Vec::new();
    collect_test_files(project_dir, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_test_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), OpError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let entry = entry.map_err(|e| OpError::Io {
            action: "read directory".to_string(),
            path: dir.to_path_buf(),
            source: e,
        })?;
        // Do not follow a link out of the package (a symlink, or a Windows
        // junction): a test file reached through it would compile and run code
        // from outside the project tree.
        if is_link_entry(&entry) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name == "target" || name.starts_with('.') {
                continue;
            }
            collect_test_files(&path, out)?;
        } else if name.ends_with("_test.rv") {
            out.push(path);
        }
    }
    Ok(())
}

/// The tests in one `*_test.rv` file, and whether it defines the per-test
/// `setup_each` and `teardown_each` hooks.
#[derive(Debug, Default)]
struct TestFile {
    tests: Vec<String>,
    /// The tests declared to return a `Result`, which fail on `Err`.
    fallible: Vec<String>,
    setup: bool,
    teardown: bool,
}

/// Parse `file` and return its zero-argument `test_*` functions and hooks.
fn test_functions_in(file: &Path) -> Result<TestFile, OpError> {
    let source = std::fs::read_to_string(file).map_err(|e| OpError::Io {
        action: "read".to_string(),
        path: file.to_path_buf(),
        source: e,
    })?;
    let tokens = crate::lexer::Lexer::new(source, file.to_path_buf())
        .tokenize()
        .map_err(|e| OpError::TestParse {
            file: file.to_path_buf(),
            message: format!("{}", e),
        })?;
    let parsed = crate::parser::parse(&tokens).map_err(|e| OpError::TestParse {
        file: file.to_path_buf(),
        message: format!("{}", e),
    })?;
    let mut found = TestFile::default();
    for item in &parsed.items {
        if let crate::ast::DeclKind::Function(func) = &item.kind {
            if !func.params.is_empty() {
                continue;
            }
            if func.name.starts_with("test_") {
                found.tests.push(func.name.clone());
                if returns_result(func) {
                    found.fallible.push(func.name.clone());
                }
            }
            found.setup |= func.name == "setup_each";
            found.teardown |= func.name == "teardown_each";
        }
    }
    Ok(found)
}

fn returns_result(func: &crate::ast::Function) -> bool {
    matches!(
        func.ret.as_ref().map(|t| &t.kind),
        Some(crate::ast::TypeKind::Path(p)) if p.segments.last().is_some_and(|s| s.name == "Result")
    )
}

/// The `import` path the generated dispatcher uses to reach `file` from the
/// project root: a `./`-prefixed, forward-slashed path with the `.rv`
/// extension dropped.
fn test_import_path(project_dir: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(project_dir).unwrap_or(file);
    let rel = rel.with_extension("");
    let joined = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    format!("./{}", joined)
}

/// Render a runner that imports a test file's functions and calls the one named
/// by the first process argument. Running it per test name isolates panics.
/// `setup_each` runs before the test and `teardown_each` after it, also when
/// the test fails.
fn generate_test_dispatcher(import: &str, found: &TestFile) -> String {
    let names = &found.tests;
    let mut imported = names.clone();
    if found.setup {
        imported.push("setup_each".to_string());
    }
    if found.teardown {
        imported.push("teardown_each".to_string());
    }
    let mut src = String::from("from std.env import arg_at, exit\n");
    if found.teardown {
        src.push_str("from std.sync import catch_panic\nfrom std.test import skip_raises\n");
    }
    src.push_str(&format!(
        "from \"{}\" import {}\n\n",
        import,
        imported.join(", ")
    ));
    src.push_str("fun __rvpm_run(name: str) {\n");
    for (i, name) in names.iter().enumerate() {
        let kw = if i == 0 { "if" } else { "} else if" };
        src.push_str(&format!("    {} name.equals(\"{}\") {{\n", kw, name));
        if found.fallible.contains(name) {
            src.push_str(&format!(
                "        if let Err(e) = {name}() {{\n            panic(\"the test returned Err: ${{e.__failure_text()}}\")\n        }}\n"
            ));
        } else {
            src.push_str(&format!("        {name}()\n"));
        }
    }
    src.push_str("    }\n}\n\nfun main() {\n    let name = arg_at(1)\n");
    if found.setup {
        src.push_str("    setup_each()\n");
    }
    if !found.teardown {
        // A skip ends the process itself (std.test.skip exits with SKIP_EXIT),
        // and a failure panics at its own line.
        src.push_str("    __rvpm_run(name)\n");
    } else {
        // Run teardown whatever the test did: skip panics here instead of
        // exiting, and only the test's own panic decides the outcome.
        src.push_str("    skip_raises(true)\n");
        src.push_str("    let failure = catch_panic(() => __rvpm_run(name))\n");
        src.push_str("    let cleanup = catch_panic(() => teardown_each())\n");
        src.push_str("    var skipped = \"\"\n");
        src.push_str("    var skip_hit = false\n");
        src.push_str("    if let Some(msg) = failure {\n");
        src.push_str(&format!(
            "        if not msg.starts_with(\"{SKIP_PANIC}\") {{\n            panic(msg)\n        }}\n"
        ));
        src.push_str(&format!(
            "        skipped = msg.remove_prefix(\"{SKIP_PANIC}\")\n        skip_hit = true\n    }}\n"
        ));
        src.push_str("    if let Some(msg) = cleanup {\n        panic(\"teardown_each failed: \" + msg)\n    }\n");
        src.push_str(&format!(
            "    if skip_hit {{\n        print(\"{SKIP_LINE}\" + skipped)\n        exit({SKIP_EXIT})\n    }}\n"
        ));
    }
    src.push_str("}\n");
    src
}

/// Build a manifest carrying only the one dependency `key`, reusing the
/// package identity from `base`.
fn single_dep_manifest(base: &Manifest, key: &str) -> Manifest {
    let mut m = base.clone();
    m.dependencies.retain(|d| d.path == key);
    m
}

/// Insert or update a `[dependencies]` entry in `toml_text`, preserving
/// formatting and comments. Returns the new text and what changed.
fn upsert_dependency(
    toml_text: &str,
    key: &str,
    constraint: &str,
) -> Result<(String, AddOutcome), OpError> {
    use toml_edit::{value, DocumentMut, Item, Table};

    let mut doc: DocumentMut = toml_text
        .parse()
        .map_err(|e: toml_edit::TomlError| OpError::ManifestEdit(e.to_string()))?;

    if doc.get("dependencies").is_none() {
        let mut t = Table::new();
        t.set_implicit(false);
        doc["dependencies"] = Item::Table(t);
    }
    let deps = doc["dependencies"]
        .as_table_mut()
        .ok_or_else(|| OpError::ManifestEdit("[dependencies] is not a table".to_string()))?;

    let outcome = match deps.get(key).and_then(|i| i.as_str()) {
        Some(prev) if prev == constraint => AddOutcome::Unchanged,
        Some(prev) => AddOutcome::Updated {
            previous: prev.to_string(),
        },
        None => AddOutcome::Added,
    };
    deps[key] = value(constraint);

    Ok((doc.to_string(), outcome))
}

fn read_to_string(path: &Path) -> Result<String, OpError> {
    std::fs::read_to_string(path).map_err(|e| OpError::Io {
        action: "read".to_string(),
        path: path.to_path_buf(),
        source: e,
    })
}

fn write_file(path: &Path, contents: &str) -> Result<(), OpError> {
    std::fs::write(path, contents).map_err(|e| OpError::Io {
        action: "write".to_string(),
        path: path.to_path_buf(),
        source: e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempProject {
        root: PathBuf,
    }

    impl TempProject {
        fn new(tag: &str) -> TempProject {
            let mut root = std::env::temp_dir();
            root.push(format!(
                "rvpm-ops-{}-{}-{}",
                tag,
                std::process::id(),
                next_counter()
            ));
            std::fs::create_dir_all(&root).expect("create temp project");
            TempProject { root }
        }

        fn write_manifest(&self, text: &str) {
            std::fs::write(self.root.join(MANIFEST_FILE_NAME), text).expect("write rv.toml");
        }

        fn manifest_text(&self) -> String {
            std::fs::read_to_string(self.root.join(MANIFEST_FILE_NAME)).expect("read rv.toml")
        }

        fn lock(&self) -> LockFile {
            LockFile::load(self.root.join(LOCK_FILE_NAME)).expect("load rv.lock")
        }

        /// Seed a cache entry under `cache_root` for a package version.
        fn seed(&self, cache_root: &Path, source: &str, version: &str, files: &[(&str, &str)]) {
            let gh = GithubPath::parse(source).expect("github path");
            let dir = pkg::cache_dir_in(cache_root, &gh.host, &gh.user, &gh.repo, version);
            std::fs::create_dir_all(&dir).expect("create cache dir");
            for (rel, contents) in files {
                let path = dir.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("create parent");
                }
                std::fs::write(&path, contents).expect("write seed");
            }
        }

        fn cache_root(&self) -> PathBuf {
            self.root.join("cache")
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn next_counter() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        COUNTER.fetch_add(1, Ordering::Relaxed)
    }

    const APP_MANIFEST: &str =
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n# keep this comment\n";

    #[test]
    fn collect_ffi_rejects_parent_dir_source() {
        let proj = TempProject::new("ffi-parent");
        let ffi = Ffi {
            sources: vec!["../outside.c".to_string()],
            ..Ffi::default()
        };
        let mut sources = Vec::new();
        let mut libs = Vec::new();
        let mut link_args = Vec::new();

        let err =
            collect_ffi(&ffi, &proj.root, &mut sources, &mut libs, &mut link_args).unwrap_err();

        assert!(
            matches!(&err, OpError::UnsafeFfiSource { source, .. } if source == "../outside.c"),
            "expected an unsafe ffi source error, got {err:?}"
        );
        assert!(sources.is_empty());
    }

    #[test]
    fn collect_ffi_accepts_existing_in_tree_source() {
        let proj = TempProject::new("ffi-inside");
        std::fs::create_dir_all(proj.root.join("c")).expect("mkdir c");
        std::fs::write(
            proj.root.join("c/native.c"),
            "int raven_native(void){return 1;}\n",
        )
        .expect("write c source");
        let ffi = Ffi {
            sources: vec!["c/native.c".to_string()],
            libs: vec!["m".to_string()],
            link_args: vec!["-Wl,--as-needed".to_string()],
        };
        let mut sources = Vec::new();
        let mut libs = Vec::new();
        let mut link_args = Vec::new();

        collect_ffi(&ffi, &proj.root, &mut sources, &mut libs, &mut link_args)
            .expect("in-tree source");

        assert_eq!(sources.len(), 1);
        assert!(sources[0].ends_with("c/native.c") || sources[0].ends_with("c\\native.c"));
        assert_eq!(libs, vec!["m".to_string()]);
        assert_eq!(link_args, vec!["-Wl,--as-needed".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn collect_ffi_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let proj = TempProject::new("ffi-link");
        let outside = TempProject::new("ffi-outside");
        std::fs::write(
            outside.root.join("native.c"),
            "int outside(void){return 0;}\n",
        )
        .expect("write outside source");
        symlink(outside.root.join("native.c"), proj.root.join("native.c"))
            .expect("create source symlink");
        let ffi = Ffi {
            sources: vec!["native.c".to_string()],
            ..Ffi::default()
        };
        let mut sources = Vec::new();
        let mut libs = Vec::new();
        let mut link_args = Vec::new();

        let err =
            collect_ffi(&ffi, &proj.root, &mut sources, &mut libs, &mut link_args).unwrap_err();

        assert!(
            matches!(&err, OpError::UnsafeFfiSource { source, .. } if source == "native.c"),
            "expected a symlink escape error, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discover_test_files_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let proj = TempProject::new("symlink");
        std::fs::create_dir_all(proj.root.join("src")).expect("create src");
        std::fs::write(proj.root.join("src/inside_test.rv"), "fun test_a() {}\n")
            .expect("write inside test");
        // A directory outside the package, with its own test file.
        let outside = TempProject::new("symlink-outside");
        std::fs::write(outside.root.join("outside_test.rv"), "fun test_b() {}\n")
            .expect("write outside test");
        // A directory symlink inside the package pointing at the outside tree.
        symlink(&outside.root, proj.root.join("linked")).expect("create symlink");

        let found = discover_test_files(&proj.root).expect("discover test files");
        assert!(
            found.iter().any(|p| p.ends_with("inside_test.rv")),
            "the package's own test file must be found: {found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|p| p.to_string_lossy().contains("outside_test")),
            "a test file reached only through a directory symlink must not be discovered: {found:?}"
        );
    }

    #[test]
    fn add_appends_dependency_and_writes_lock() {
        let proj = TempProject::new("add");
        proj.write_manifest(APP_MANIFEST);
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );

        let report =
            add_in(&proj.root, "github.com/acme/foo", Some("v1.0.0"), &cache).expect("add");
        assert_eq!(report.package_count, 1);

        let text = proj.manifest_text();
        assert!(
            text.contains("github.com/acme/foo"),
            "dep written: {}",
            text
        );
        assert!(text.contains("keep this comment"), "comment preserved");
        let m = Manifest::from_toml_str(&text).expect("re-parses");
        assert!(m
            .dependencies
            .iter()
            .any(|d| d.path == "github.com/acme/foo"));

        let lock = proj.lock();
        let foo = lock
            .packages
            .iter()
            .find(|p| p.source == "github.com/acme/foo")
            .expect("foo in lock");
        assert_eq!(foo.version, "v1.0.0");
        assert!(foo.hash.starts_with("sha256:"));
    }

    #[test]
    fn failed_add_leaves_manifest_and_lock_untouched() {
        let proj = TempProject::new("addfail");
        proj.write_manifest(APP_MANIFEST);
        let cache = proj.cache_root();
        // A constraint containing `..` is rejected during resolution, so the
        // add fails before any file is written and without network access.
        let result = add_in(&proj.root, "github.com/acme/foo", Some("../evil"), &cache);
        assert!(result.is_err(), "add must fail on an invalid constraint");
        // The manifest is untouched and no lock was written, so a failed add
        // does not leave the project half-changed.
        assert_eq!(
            proj.manifest_text(),
            APP_MANIFEST,
            "rv.toml must be unchanged after a failed add"
        );
        assert!(
            !proj.root.join(LOCK_FILE_NAME).exists(),
            "no rv.lock must be written after a failed add"
        );
    }

    #[test]
    fn add_without_a_version_picks_the_newest_semver_tag() {
        let proj = TempProject::new("addlatest");
        proj.write_manifest(APP_MANIFEST);
        let cache = proj.cache_root();
        let sha = "4444444444444444444444444444444444444444";
        pkg::test_remote::set(
            "github.com/acme/latestpick",
            &[
                (
                    "5555555555555555555555555555555555555555",
                    "refs/tags/v0.9.0",
                ),
                (sha, "refs/tags/v0.10.0"),
                (
                    "6666666666666666666666666666666666666666",
                    "refs/heads/main",
                ),
            ],
        );
        let dir = pkg::cache_dir_for(
            &cache,
            "github.com",
            "acme",
            "latestpick",
            "v0.10.0",
            Some(sha),
        );
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lib.rv"), "fun f() {}\n").unwrap();

        add_in(&proj.root, "github.com/acme/latestpick", None, &cache).expect("add");
        let m = Manifest::from_toml_str(&proj.manifest_text()).unwrap();
        assert_eq!(m.dependencies[0].constraint, "v0.10.0");
        let lock = proj.lock();
        assert_eq!(lock.packages[0].commit.as_deref(), Some(sha));
    }

    #[test]
    fn add_without_a_version_fails_cleanly_when_no_tag_resolves() {
        let proj = TempProject::new("addnotag");
        proj.write_manifest(APP_MANIFEST);
        let cache = proj.cache_root();
        // Unreachable remote.
        assert!(add_in(&proj.root, "github.com/acme/nowhere", None, &cache).is_err());
        // A remote with no semver tags.
        pkg::test_remote::set(
            "github.com/acme/notags",
            &[(
                "7777777777777777777777777777777777777777",
                "refs/heads/main",
            )],
        );
        let err = add_in(&proj.root, "github.com/acme/notags", None, &cache).unwrap_err();
        assert!(err.to_string().contains("no semver release tags"), "{err}");
        assert_eq!(proj.manifest_text(), APP_MANIFEST, "rv.toml untouched");
        assert!(!proj.root.join(LOCK_FILE_NAME).exists());
    }

    #[test]
    fn add_rejects_a_case_variant_and_a_subpath() {
        let proj = TempProject::new("addcase");
        let text = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/perch\" = \"v1.0.0\"\n";
        proj.write_manifest(text);
        let cache = proj.cache_root();
        let err = add_in(&proj.root, "github.com/Acme/Perch", Some("v1.0.0"), &cache).unwrap_err();
        assert!(matches!(err, OpError::CaseConflict { .. }), "{err:?}");
        let err = add_in(&proj.root, "github.com/acme/other/sub", Some("v1"), &cache).unwrap_err();
        assert!(matches!(err, OpError::SubpathDependency(_)), "{err:?}");
        assert_eq!(proj.manifest_text(), text);
    }

    #[test]
    fn install_drops_a_dependency_removed_from_the_manifest() {
        let proj = TempProject::new("removed");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n\"github.com/acme/bar\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        for name in ["foo", "bar"] {
            proj.seed(
                &cache,
                &format!("github.com/acme/{}", name),
                "v1.0.0",
                &[("lib.rv", "fun f() {}\n")],
            );
        }
        install_in(&proj.root, &cache).expect("install");
        assert_eq!(proj.lock().packages.len(), 2);

        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let (outcome, report) = install_in(&proj.root, &cache).expect("install");
        assert_eq!(outcome, InstallOutcome::Validated);
        assert!(
            report.outcome_lines.iter().any(|l| l.contains("Removed 1")),
            "{:?}",
            report.outcome_lines
        );
        let lock = proj.lock();
        assert_eq!(lock.packages.len(), 1);
        assert_eq!(lock.packages[0].source, "github.com/acme/foo");
    }

    #[test]
    fn remove_drops_the_dependency_and_what_only_it_needed() {
        let proj = TempProject::new("remove");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/top\" = \"v1.0.0\"\n\"github.com/acme/keep\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/top",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"top\"\nversion = \"1.0.0\"\n\n[dependencies]\n\"github.com/acme/inner\" = \"v1.0.0\"\n",
            )],
        );
        for name in ["inner", "keep"] {
            proj.seed(
                &cache,
                &format!("github.com/acme/{}", name),
                "v1.0.0",
                &[("lib.rv", "fun f() {}\n")],
            );
        }
        install_in(&proj.root, &cache).expect("install");
        assert_eq!(proj.lock().packages.len(), 3);

        remove_in(&proj.root, "github.com/Acme/Top", &cache).expect("remove");
        let m = Manifest::from_toml_str(&proj.manifest_text()).unwrap();
        assert_eq!(m.dependencies.len(), 1);
        assert_eq!(m.dependencies[0].path, "github.com/acme/keep");
        let lock = proj.lock();
        assert_eq!(lock.packages.len(), 1);
        assert_eq!(lock.packages[0].source, "github.com/acme/keep");

        let err = remove_in(&proj.root, "github.com/acme/absent", &cache).unwrap_err();
        assert!(matches!(err, OpError::UnknownPackage(_)), "{err:?}");
    }

    #[test]
    fn locked_mode_never_writes_the_lock() {
        let proj = TempProject::new("locked");
        let with_dep = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n";
        proj.write_manifest(with_dep);
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[("lib.rv", "fun f() {}\n")],
        );

        let (missing, ok, stale) = {
            let _guard = LockedGuard::on();
            let missing = install_in(&proj.root, &cache).unwrap_err();
            set_locked(false);
            install_in(&proj.root, &cache).expect("unlocked install writes the lock");
            set_locked(true);
            let ok = install_in(&proj.root, &cache).map(|r| r.0);
            proj.write_manifest("[package]\nname = \"app\"\nversion = \"0.1.0\"\n");
            let stale = install_in(&proj.root, &cache).unwrap_err();
            (missing, ok, stale)
        };
        assert!(
            missing.to_string().contains("rv.lock is missing"),
            "{missing}"
        );
        assert_eq!(
            ok.expect("a current lock passes"),
            InstallOutcome::Validated
        );
        assert!(stale.to_string().contains("--locked"), "{stale}");
        assert_eq!(proj.lock().packages.len(), 1, "the lock was not rewritten");
    }

    /// Turns locked mode on for this test's thread and off again, even on
    /// panic.
    struct LockedGuard;

    impl LockedGuard {
        fn on() -> LockedGuard {
            set_locked(true);
            LockedGuard
        }
    }

    impl Drop for LockedGuard {
        fn drop(&mut self) {
            set_locked(false);
        }
    }

    #[test]
    fn add_updates_existing_different_version() {
        let proj = TempProject::new("addupd");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.1.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.1.0\"\n",
            )],
        );

        let report =
            add_in(&proj.root, "github.com/acme/foo", Some("v1.1.0"), &cache).expect("add");
        assert!(report
            .outcome_lines
            .iter()
            .any(|l| l.contains("Updated") && l.contains("v1.0.0") && l.contains("v1.1.0")));

        let m = Manifest::from_toml_str(&proj.manifest_text()).expect("re-parses");
        let foo = m
            .dependencies
            .iter()
            .find(|d| d.path == "github.com/acme/foo")
            .unwrap();
        assert_eq!(foo.constraint, "v1.1.0");
        assert_eq!(proj.lock().packages[0].version, "v1.1.0");
    }

    #[test]
    fn install_validates_existing_lock() {
        let proj = TempProject::new("installok");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );
        // First install resolves a fresh lock.
        let (outcome, _) = install_in(&proj.root, &cache).expect("first install");
        assert_eq!(outcome, InstallOutcome::Resolved);
        // Second install validates it.
        let (outcome, _) = install_in(&proj.root, &cache).expect("second install");
        assert_eq!(outcome, InstallOutcome::Validated);
    }

    #[test]
    fn install_detects_tampered_cache() {
        let proj = TempProject::new("tamper");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );
        let (outcome, _) = install_in(&proj.root, &cache).expect("resolve lock");
        assert_eq!(outcome, InstallOutcome::Resolved);

        // Tamper with a cached file after locking.
        let gh = GithubPath::parse("github.com/acme/foo").unwrap();
        let dir = pkg::cache_dir_in(&cache, &gh.host, &gh.user, &gh.repo, "v1.0.0");
        let f = dir.join("rv.toml");
        let mut contents = std::fs::read_to_string(&f).unwrap();
        contents.push_str("\n# tampered\n");
        std::fs::write(&f, contents).unwrap();

        let err = install_in(&proj.root, &cache).unwrap_err();
        match err {
            OpError::Lock(LockError::HashMismatch { source, .. }) => {
                assert_eq!(source, "github.com/acme/foo");
            }
            other => panic!("expected HashMismatch, got {:?}", other),
        }
    }

    #[test]
    fn install_without_lock_writes_fresh() {
        let proj = TempProject::new("nolock");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );
        assert!(!proj.root.join(LOCK_FILE_NAME).exists());
        let (outcome, report) = install_in(&proj.root, &cache).expect("install");
        assert_eq!(outcome, InstallOutcome::Resolved);
        assert_eq!(report.package_count, 1);
        assert!(proj.root.join(LOCK_FILE_NAME).exists());
    }

    #[test]
    fn update_bumps_locked_version() {
        let proj = TempProject::new("update");
        // Start pinned at v1.0.0.
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.1.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.1.0\"\n",
            )],
        );
        let (_, _) = install_in(&proj.root, &cache).expect("install");
        let before = proj.lock();
        assert_eq!(before.packages[0].version, "v1.0.0");
        let old_hash = before.packages[0].hash.clone();

        // Bump the ref in rv.toml, then update just that package.
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.1.0\"\n",
        );
        update_in(&proj.root, Some("github.com/acme/foo"), &cache).expect("update");

        let after = proj.lock();
        let foo = after
            .packages
            .iter()
            .find(|p| p.source == "github.com/acme/foo")
            .unwrap();
        assert_eq!(foo.version, "v1.1.0");
        assert_ne!(foo.hash, old_hash);
    }

    #[test]
    fn selective_update_prunes_a_removed_transitive_dependency() {
        // a@v1 depends on old@v1; a@v2 has no dependencies. After updating a to
        // v2, old must be pruned from the lock. Regression for #575.
        let proj = TempProject::new("prune");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/a\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/a",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"a\"\nversion = \"1.0.0\"\n\n[dependencies]\n\"github.com/acme/old\" = \"v1.0.0\"\n",
            )],
        );
        proj.seed(
            &cache,
            "github.com/acme/old",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"old\"\nversion = \"1.0.0\"\n",
            )],
        );
        proj.seed(
            &cache,
            "github.com/acme/a",
            "v2.0.0",
            &[("rv.toml", "[package]\nname = \"a\"\nversion = \"2.0.0\"\n")],
        );

        install_in(&proj.root, &cache).expect("install");
        let before = proj.lock();
        assert!(
            before
                .packages
                .iter()
                .any(|p| p.source == "github.com/acme/old"),
            "old should be present before the update"
        );

        // Bump a to v2 (which drops old) and update just a.
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/a\" = \"v2.0.0\"\n",
        );
        update_in(&proj.root, Some("github.com/acme/a"), &cache).expect("update");

        let after = proj.lock();
        assert!(
            after
                .packages
                .iter()
                .any(|p| p.source == "github.com/acme/a" && p.version == "v2.0.0"),
            "a should be bumped to v2"
        );
        assert!(
            !after
                .packages
                .iter()
                .any(|p| p.source == "github.com/acme/old"),
            "old should be pruned, lock was: {:?}",
            after.packages
        );
    }

    #[test]
    fn install_regenerates_a_transitively_incomplete_lock() {
        // The lock lists a@v1 but omits the old@v1 that a@v1 declares. install
        // must detect the gap and re-resolve a complete lock. Regression for
        // #576.
        let proj = TempProject::new("incomplete");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/a\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/a",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"a\"\nversion = \"1.0.0\"\n\n[dependencies]\n\"github.com/acme/old\" = \"v1.0.0\"\n",
            )],
        );
        proj.seed(
            &cache,
            "github.com/acme/old",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"old\"\nversion = \"1.0.0\"\n",
            )],
        );

        // Hand-write a lock that covers the direct dep but omits the transitive
        // old@v1.
        let a_dir = pkg::cache_dir_in(&cache, "github.com", "acme", "a", "v1.0.0");
        let a_hash = crate::lock::tree_hash(&a_dir).expect("hash");
        let partial = format!(
            "version = 1\n\n[[package]]\nsource = \"github.com/acme/a\"\nversion = \"v1.0.0\"\nhash = \"{}\"\n",
            a_hash
        );
        write_file(&proj.root.join(LOCK_FILE_NAME), &partial).expect("write partial lock");

        let (outcome, _) = install_in(&proj.root, &cache).expect("install");
        assert_eq!(
            outcome,
            InstallOutcome::Resolved,
            "an incomplete lock must be regenerated, not validated"
        );
        let after = proj.lock();
        assert!(
            after
                .packages
                .iter()
                .any(|p| p.source == "github.com/acme/old"),
            "the regenerated lock must include the missing transitive dependency"
        );
    }

    #[test]
    fn update_unknown_package_is_rejected() {
        let proj = TempProject::new("updunknown");
        proj.write_manifest(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n",
        );
        let cache = proj.cache_root();
        proj.seed(
            &cache,
            "github.com/acme/foo",
            "v1.0.0",
            &[(
                "rv.toml",
                "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
            )],
        );
        let err = update_in(&proj.root, Some("github.com/acme/bar"), &cache).unwrap_err();
        assert!(matches!(err, OpError::UnknownPackage(_)));
    }

    #[test]
    fn build_reports_missing_entry() {
        // A project with no dependencies and no src/main.rv: install
        // resolves an empty lock, then build fails on the missing entry
        // before any compilation or linking is attempted.
        let proj = TempProject::new("noentry");
        proj.write_manifest("[package]\nname = \"app\"\nversion = \"0.1.0\"\n");
        let cache = proj.cache_root();
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let err = build_in(&proj.root, &cache).unwrap_err();
        match err {
            OpError::MissingEntry(p) => {
                assert!(p.ends_with("src/main.rv") || p.ends_with("src\\main.rv"))
            }
            other => panic!("expected MissingEntry, got {:?}", other),
        }
    }

    #[test]
    fn build_type_checks_a_library() {
        // A package with a `lib.rv` and no `src/main.rv` is type-checked rather
        // than compiled to a binary, so the report carries no binary path.
        let proj = TempProject::new("lib");
        proj.write_manifest("[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n");
        std::fs::write(
            proj.root.join(LIB_ENTRY_FILE),
            "fun add(a: int, b: int) -> int {\n    return a + b\n}\n",
        )
        .expect("write lib.rv");
        let cache = proj.cache_root();
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let report = build_in(&proj.root, &cache).expect("library type-checks");
        assert!(report.binary.is_none(), "a library produces no binary");
        assert!(report
            .outcome_lines
            .iter()
            .any(|l| l.contains("Checked library")));
    }

    #[test]
    fn run_rejects_a_library() {
        // `run` has nothing to execute for a library.
        let proj = TempProject::new("librun");
        proj.write_manifest("[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n");
        std::fs::write(
            proj.root.join(LIB_ENTRY_FILE),
            "fun add(a: int, b: int) -> int {\n    return a + b\n}\n",
        )
        .expect("write lib.rv");
        let cache = proj.cache_root();
        std::fs::create_dir_all(&cache).expect("mkdir cache");
        let err = run_package_in(&proj.root, &[], &cache).unwrap_err();
        assert!(matches!(err, OpError::NotRunnable), "got {:?}", err);
    }

    #[test]
    fn discovers_test_files_and_skips_target() {
        let proj = TempProject::new("disc");
        std::fs::create_dir_all(proj.root.join("src")).unwrap();
        std::fs::create_dir_all(proj.root.join("target")).unwrap();
        std::fs::write(proj.root.join("src").join("math_test.rv"), "").unwrap();
        std::fs::write(proj.root.join("src").join("helper.rv"), "").unwrap();
        std::fs::write(proj.root.join("target").join("stale_test.rv"), "").unwrap();
        let found = discover_test_files(&proj.root).unwrap();
        assert_eq!(found.len(), 1, "found: {:?}", found);
        assert!(found[0].ends_with("math_test.rv"));
    }

    #[test]
    fn collects_zero_arg_test_functions() {
        let proj = TempProject::new("fns");
        let f = proj.root.join("a_test.rv");
        std::fs::write(
            &f,
            "fun test_a() {}\nfun test_b(x: int) {}\nfun helper() {}\nfun test_c() {}\n",
        )
        .unwrap();
        let found = test_functions_in(&f).unwrap();
        assert_eq!(
            found.tests,
            vec!["test_a".to_string(), "test_c".to_string()]
        );
        assert!(!found.setup && !found.teardown);
    }

    #[test]
    fn dispatcher_imports_and_calls_by_name() {
        let mut found = TestFile {
            tests: vec!["test_a".to_string(), "test_b".to_string()],
            ..Default::default()
        };
        let src = generate_test_dispatcher("./src/a_test", &found);
        assert!(src.contains("from \"./src/a_test\" import test_a, test_b"));
        assert!(src.contains("if name.equals(\"test_a\") {"));
        assert!(src.contains("} else if name.equals(\"test_b\") {"));
        assert!(src.contains("test_a()"));
        assert!(src.contains("test_b()"));
        assert!(src.contains("    __rvpm_run(name)\n"));
        assert!(!src.contains("catch_panic"));

        found.setup = true;
        found.teardown = true;
        let src = generate_test_dispatcher("./src/a_test", &found);
        assert!(src.contains("import test_a, test_b, setup_each, teardown_each"));
        assert!(src.contains("    setup_each()\n"));
        assert!(src.contains("catch_panic(() => __rvpm_run(name))"));
    }

    #[test]
    fn a_test_returning_a_result_fails_on_err() {
        let proj = TempProject::new("fallible");
        let f = proj.root.join("a_test.rv");
        std::fs::write(
            &f,
            "fun test_a() {}\nfun test_b() -> Result[int, str] {\n    return Err(\"x\")\n}\n",
        )
        .unwrap();
        let found = test_functions_in(&f).unwrap();
        assert_eq!(found.fallible, vec!["test_b".to_string()]);
        let src = generate_test_dispatcher("./a_test", &found);
        assert!(src.contains("        test_a()\n"));
        assert!(src.contains("if let Err(e) = test_b() {"));
    }

    #[test]
    fn skip_reason_needs_the_skip_exit() {
        let out = b"hello\nrvpm-skip: windows only\n";
        let skipped = exit_with(SKIP_EXIT);
        assert_eq!(
            skip_reason(Some(&skipped), out).as_deref(),
            Some("windows only")
        );
        // A failing test whose output quotes the marker is still a failure.
        let failed = exit_with(101);
        assert_eq!(skip_reason(Some(&failed), out), None);
        assert_eq!(skip_reason(None, out), None);
    }

    fn exit_with(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
    }

    #[test]
    fn import_path_is_relative_and_forward_slashed() {
        let proj = TempProject::new("imp");
        let f = proj.root.join("src").join("math_test.rv");
        assert_eq!(test_import_path(&proj.root, &f), "./src/math_test");
    }

    #[test]
    fn output_binary_path_uses_package_name() {
        let p = output_binary_path(Path::new("/proj"), "demo");
        if cfg!(windows) {
            assert!(
                p.ends_with("target/raven-out/demo.exe")
                    || p.ends_with("target\\raven-out\\demo.exe")
            );
        } else {
            assert!(p.ends_with("target/raven-out/demo"));
        }
    }

    #[test]
    fn package_build_lock_serializes_publishers() {
        let proj = TempProject::new("build-lock");
        let binary = output_binary_path(&proj.root, "demo");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        let first = PackageBuildLock::acquire(&binary).expect("first lock");
        let (tx, rx) = std::sync::mpsc::channel();
        let second_binary = binary.clone();
        let waiter = std::thread::spawn(move || {
            let second = PackageBuildLock::acquire(&second_binary).expect("second lock");
            tx.send(()).unwrap();
            drop(second);
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "the second publisher acquired the package lock too early"
        );
        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("second publisher acquires after release");
        waiter.join().unwrap();
    }

    #[test]
    fn atomic_write_replaces_an_existing_fingerprint() {
        let proj = TempProject::new("atomic-fingerprint");
        let path = proj.root.join("demo.fingerprint");
        atomic_write(&path, b"old").expect("first publication");
        atomic_write(&path, b"new").expect("replacement publication");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn upsert_creates_dependencies_section() {
        let (text, outcome) =
            upsert_dependency(APP_MANIFEST, "github.com/acme/foo", "v1.0.0").expect("upsert");
        assert_eq!(outcome, AddOutcome::Added);
        assert!(text.contains("[dependencies]"));
        assert!(Manifest::from_toml_str(&text).is_ok());
    }

    #[test]
    fn upsert_same_version_is_unchanged() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"github.com/acme/foo\" = \"v1.0.0\"\n";
        let (_, outcome) =
            upsert_dependency(base, "github.com/acme/foo", "v1.0.0").expect("upsert");
        assert_eq!(outcome, AddOutcome::Unchanged);
    }
}
