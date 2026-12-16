//! Package fetching and the shared content cache for rvpm.
//!
//! A GitHub dependency `github.com/<user>/<repo>@<version>` is resolved by
//! downloading the named tag or branch into a cache shared across projects.
//! The cache lives at `<cache_root>/<host>/<user>/<repo>@<version>~<commit>`
//! when the commit is known (`<repo>@<version>` otherwise). A version is
//! fetched as a gzip tarball through codeload (one HTTP GET, no history),
//! falling back to git when that is unavailable.
//!
//! Version-constraint resolution (semver ranges) is out of scope here.
//! This module takes an explicit `version` string that is a git tag or
//! branch and fetches it. The lock file (`rv.lock`) is built on top in
//! `raven::lock`.
//!
//! See `docs/guide/rvpm.md` for the cache layout and fetch strategy.

pub mod index;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// An error produced while fetching a package or touching the cache.
#[derive(Debug)]
pub enum PkgError {
    /// A filesystem operation against the cache failed.
    Io {
        action: String,
        path: PathBuf,
        source: std::io::Error,
    },
    /// The `git` executable could not be launched.
    GitNotFound(std::io::Error),
    /// The requested tag or branch does not exist on the remote.
    MissingRef { reference: String, stderr: String },
    /// `git clone` failed for a reason other than a missing ref.
    CloneFailed {
        url: String,
        reference: String,
        stderr: String,
    },
    /// The cache destination contains a parent (`..`) component, which would
    /// place it outside the cache root. A defense-in-depth check at directory
    /// creation, independent of the upstream component validation.
    UnsafeCachePath { path: PathBuf },
    /// A GitHub user or repository name used a character outside
    /// `[A-Za-z0-9._-]`.
    InvalidName { name: String },
    /// A version is not a usable git ref, or a commit is not a full SHA.
    InvalidRef { reference: String },
    /// The operation needs the network but `RVPM_OFFLINE` is set.
    Offline { what: String },
    /// `rvpm add` without a version found no semver tag to pick.
    NoReleaseTags { url: String },
}

impl fmt::Display for PkgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PkgError::Io {
                action,
                path,
                source,
            } => write!(f, "cannot {} '{}': {}", action, path.display(), source),
            PkgError::GitNotFound(source) => {
                write!(f, "git is not installed or not on PATH: {}", source)
            }
            PkgError::MissingRef { reference, stderr } => write!(
                f,
                "tag or branch '{}' was not found on the remote: {}",
                reference,
                stderr.trim()
            ),
            PkgError::CloneFailed {
                url,
                reference,
                stderr,
            } => write!(
                f,
                "git clone of '{}' at '{}' failed: {}",
                url,
                reference,
                stderr.trim()
            ),
            PkgError::UnsafeCachePath { path } => write!(
                f,
                "refusing to create cache directory outside the cache root: '{}'",
                path.display()
            ),
            PkgError::InvalidName { name } => write!(
                f,
                "'{}' is not a valid GitHub user or repository name (use only letters, digits, '.', '_', and '-')",
                name
            ),
            PkgError::InvalidRef { reference } => write!(
                f,
                "'{}' is not a valid git tag, branch, or commit",
                reference
            ),
            PkgError::Offline { what } => {
                write!(f, "{} needs the network, but RVPM_OFFLINE is set", what)
            }
            PkgError::NoReleaseTags { url } => write!(
                f,
                "{} has no semver release tags; pass an explicit ref with @<tag-or-branch>",
                url
            ),
        }
    }
}

impl std::error::Error for PkgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PkgError::Io { source, .. } => Some(source),
            PkgError::GitNotFound(source) => Some(source),
            _ => None,
        }
    }
}

/// The root of the shared cache.
///
/// Honors the `RVPM_CACHE_DIR` override when set; this is the supported
/// way to redirect the cache (used by tests and for isolating
/// environments). Otherwise the default is `${HOME}/.rvpm/cache`, where
/// `HOME` is `$HOME` on Unix and `%USERPROFILE%` on Windows. If neither
/// is set the cache falls back to `.rvpm/cache` under the current
/// directory.
pub fn cache_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("RVPM_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".rvpm").join("cache")
}

/// The cache directory for one package version:
/// `<cache_root>/<host>/<user>/<repo>@<version>`.
pub fn cache_dir(host: &str, user: &str, repo: &str, version: &str) -> PathBuf {
    cache_dir_in(&cache_root(), host, user, repo, version)
}

/// The cache directory for one package version under an explicit cache
/// root. Threading the root explicitly lets callers (and tests) avoid the
/// global `RVPM_CACHE_DIR` environment variable and the races it brings.
///
/// The version becomes part of a single directory name (`<repo>@<version>`), so
/// a slash in a branch ref (`feature/parser`) is percent-encoded to keep it one
/// component. The git operations receive the original version, not this name.
pub fn cache_dir_in(root: &Path, host: &str, user: &str, repo: &str, version: &str) -> PathBuf {
    cache_dir_for(root, host, user, repo, version, None)
}

/// The cache directory for a version, keyed on its commit when one is known:
/// `<repo>@<version>~<commit>`. `~` cannot appear in a git ref, so the two
/// forms never collide, and a branch that moves lands in a new directory.
pub fn cache_dir_for(
    root: &Path,
    host: &str,
    user: &str,
    repo: &str,
    version: &str,
    commit: Option<&str>,
) -> PathBuf {
    let mut name = format!("{}@{}", repo, encode_cache_version(version));
    if let Some(commit) = commit {
        name.push('~');
        name.push_str(commit);
    }
    root.join(host).join(user).join(name)
}

/// Percent-encode the characters that would break a version's use as a single
/// cache directory component. A `/` is valid in a Git branch ref
/// (`release/2.x`); `<`, `>`, `"`, and `|` pass `git check-ref-format` but are
/// forbidden in a Windows filename, so a Git-valid ref using them would fail on
/// Windows before the fetch. Each becomes a `%XX` escape; `%` itself is encoded
/// first so the mapping is reversible and collision-free.
pub fn encode_cache_version(version: &str) -> String {
    let mut out = String::with_capacity(version.len());
    for c in version.chars() {
        match c {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push_str("%22"),
            '|' => out.push_str("%7C"),
            '?' => out.push_str("%3F"),
            '*' => out.push_str("%2A"),
            _ => out.push(c),
        }
    }
    out
}

/// Percent-encode one URL path segment, keeping only RFC 3986 unreserved
/// characters literal.
fn encode_url_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Whether `r` is safe to use as a Git ref that becomes a cache version. This
/// follows `git check-ref-format`: each `/`-separated segment is non-empty and
/// does not start with `.` or end with `.lock`; the ref has no `..`, `@{`,
/// whitespace, control character, or any of `~^:?*[\`; and it does not start
/// with `-` (so it can never be read as a git option) or end with `.`.
pub fn is_safe_ref(r: &str) -> bool {
    !r.is_empty()
        && r != "@"
        && !r.starts_with('-')
        && !r.ends_with('.')
        && !r.contains("..")
        && !r.contains("@{")
        && !r.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && r.split('/').all(|seg| {
            is_safe_cache_component(seg) && !seg.starts_with('.') && !seg.ends_with(".lock")
        })
}

/// Whether `s` is a full hexadecimal git object id (SHA-1 or SHA-256).
pub fn is_commit_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is a valid GitHub user or repository name: non-empty, only
/// `[A-Za-z0-9._-]`, and not `.` or `..`.
pub fn is_valid_repo_name(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `s` is safe to use as a single path component under the package
/// cache. A package's user, repo, and version each become a directory name, so
/// each must be a single, in-tree segment: non-empty, not a current or parent
/// directory reference, and free of a path separator, a Windows drive/stream
/// colon, or a control character. This blocks a malicious dependency from
/// steering cache directory creation outside the cache root.
pub fn is_safe_cache_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':') || c.is_control())
}

/// Check every part of a fetch request before it reaches a path, URL, or git
/// command line.
fn validate_request(
    host: &str,
    user: &str,
    repo: &str,
    version: &str,
    commit: Option<&str>,
) -> Result<(), PkgError> {
    for name in [host, user, repo] {
        if !is_valid_repo_name(name) {
            return Err(PkgError::InvalidName {
                name: name.to_string(),
            });
        }
    }
    if !is_safe_ref(version) {
        return Err(PkgError::InvalidRef {
            reference: version.to_string(),
        });
    }
    if let Some(commit) = commit {
        if !is_commit_sha(commit) {
            return Err(PkgError::InvalidRef {
                reference: commit.to_string(),
            });
        }
    }
    Ok(())
}

/// True when `RVPM_OFFLINE` is set to anything but empty or `0`: rvpm then
/// serves dependencies only from the cache and never contacts a remote.
/// Unit tests always run offline.
pub fn offline() -> bool {
    if cfg!(test) {
        return true;
    }
    match std::env::var_os("RVPM_OFFLINE") {
        Some(v) => !v.is_empty() && v != "0",
        None => false,
    }
}

/// The outcome of a fetch: where the package landed, and whether it was
/// already in the cache (no network) or freshly downloaded.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub dir: PathBuf,
    /// True when the cache already held this version, so nothing was
    /// downloaded.
    pub cached: bool,
}

/// Fetch `host/user/repo` at `version` into the shared cache.
///
/// If the cache directory already exists and is non-empty this is a
/// cache hit: the existing directory is returned without contacting the
/// remote. Otherwise the version is downloaded (see [`fetch_in`]).
pub fn fetch(host: &str, user: &str, repo: &str, version: &str) -> Result<Fetched, PkgError> {
    fetch_in(&cache_root(), host, user, repo, version)
}

/// Fetch `host/user/repo` at `version` into an explicit cache root, keyed on
/// the version alone. See [`fetch_pinned_in`].
pub fn fetch_in(
    root: &Path,
    host: &str,
    user: &str,
    repo: &str,
    version: &str,
) -> Result<Fetched, PkgError> {
    fetch_pinned_in(root, host, user, repo, version, None)
}

/// Fetch `host/user/repo` at `version` into an explicit cache root. With a
/// `commit`, that exact commit is downloaded and the cache entry is keyed on
/// it, so a moved branch never reuses a stale entry.
///
/// A populated cache directory is returned as-is. Otherwise the tree is
/// downloaded as a gzip tarball (a single HTTP GET, no git history), falling
/// back to git when that is unavailable (no `curl` or `tar`, or a transient
/// error). Symlinks in the fetched tree are removed, so a package cannot point
/// the compiler or linker at files outside its own directory.
///
/// The download lands in a sibling staging directory and is promoted into
/// the final cache path with a single atomic rename once it is complete, so
/// an interrupted fetch (a killed process, a crash mid-extract) never leaves
/// a partial directory that a later run would mistake for a complete cache
/// entry.
pub fn fetch_pinned_in(
    root: &Path,
    host: &str,
    user: &str,
    repo: &str,
    version: &str,
    commit: Option<&str>,
) -> Result<Fetched, PkgError> {
    validate_request(host, user, repo, version, commit)?;
    let dest = cache_dir_for(root, host, user, repo, version, commit);
    // Defense in depth: a `..` in any component would place the cache entry
    // outside the cache root.
    if dest
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PkgError::UnsafeCachePath { path: dest.clone() });
    }
    if is_populated(&dest) {
        return Ok(Fetched {
            dir: dest,
            cached: true,
        });
    }
    if offline() {
        return Err(PkgError::Offline {
            what: format!(
                "fetching {}/{}/{}@{} (not in the cache)",
                host, user, repo, version
            ),
        });
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PkgError::Io {
            action: "create cache directory".to_string(),
            path: parent.to_path_buf(),
            source: e,
        })?;
    }

    // Stage into a sibling temp dir on the same filesystem so the promote is a
    // cheap atomic rename. Clear any leftover staging from a prior crash first.
    let staging = staging_dir(&dest);
    let _ = std::fs::remove_dir_all(&staging);
    let reference = commit.unwrap_or(version);
    let staged = download_tarball(host, user, repo, reference, &staging)
        .or_else(|_| {
            let _ = std::fs::remove_dir_all(&staging);
            let url = repo_url(host, user, repo);
            match commit {
                Some(sha) => clone_commit(&url, sha, &staging),
                None => clone_from(&url, version, &staging),
            }
        })
        .and_then(|()| remove_symlinks(&staging));
    if let Err(e) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    promote(&staging, &dest)?;
    Ok(Fetched {
        dir: dest,
        cached: false,
    })
}

fn repo_url(host: &str, user: &str, repo: &str) -> String {
    format!("https://{}/{}/{}", host, user, repo)
}

/// The sibling staging directory a fetch extracts into before promotion. It
/// sits beside the final entry (same parent, same filesystem) so the promote
/// can be a rename. The pid keeps concurrent processes from colliding.
fn staging_dir(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".rvpm-staging-{}", std::process::id()));
    dest.parent().unwrap_or(dest).join(name)
}

/// Move a completed staging directory into its final cache path with an atomic
/// rename. If another process populated `dest` first (a benign race), keep
/// theirs and discard the staging copy.
fn promote(staging: &Path, dest: &Path) -> Result<(), PkgError> {
    if is_populated(dest) {
        let _ = std::fs::remove_dir_all(staging);
        return Ok(());
    }
    // A non-populated `dest` may still exist as an empty leftover; clear it so
    // the rename does not fail on Windows, where rename onto an existing dir
    // errors.
    let _ = std::fs::remove_dir_all(dest);
    match std::fs::rename(staging, dest) {
        Ok(()) => Ok(()),
        // A racing process may have populated `dest` between our checks; if the
        // entry is good now, accept it and drop the staging copy.
        Err(_) if is_populated(dest) => {
            let _ = std::fs::remove_dir_all(staging);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(staging);
            Err(PkgError::Io {
                action: "promote cache entry".to_string(),
                path: dest.to_path_buf(),
                source: e,
            })
        }
    }
}

/// Remove every symlink under `dir`. Extracted archives and clones may carry
/// links that point outside the package; the cache keeps only real files.
fn remove_symlinks(dir: &Path) -> Result<(), PkgError> {
    let io = |path: &Path, e: std::io::Error| PkgError::Io {
        action: "scan fetched package".to_string(),
        path: path.to_path_buf(),
        source: e,
    };
    let entries = std::fs::read_dir(dir).map_err(|e| io(dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io(dir, e))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| io(&path, e))?;
        if meta.file_type().is_symlink() || is_reparse_point(&meta) {
            std::fs::remove_file(&path)
                .or_else(|_| std::fs::remove_dir(&path))
                .map_err(|e| io(&path, e))?;
        } else if meta.is_dir() {
            remove_symlinks(&path)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x0000_0400 != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Download `github.com/user/repo` at `reference` (a ref or a commit) as a
/// gzip tarball through codeload and extract it into `dest`, stripping the
/// top directory the archive carries. Only `github.com` is served this way;
/// any failure (including a missing `curl`/`tar`) returns an error so the
/// caller can fall back to git. A partial `dest` is removed on failure.
fn download_tarball(
    host: &str,
    user: &str,
    repo: &str,
    reference: &str,
    dest: &Path,
) -> Result<(), PkgError> {
    if host != "github.com" {
        return Err(PkgError::CloneFailed {
            url: host.to_string(),
            reference: reference.to_string(),
            stderr: "tarball download is only available for github.com".to_string(),
        });
    }
    let encoded_ref = reference
        .split('/')
        .map(encode_url_segment)
        .collect::<Vec<_>>()
        .join("/");
    let url = format!(
        "https://codeload.github.com/{}/{}/tar.gz/{}",
        encode_url_segment(user),
        encode_url_segment(repo),
        encoded_ref
    );

    std::fs::create_dir_all(dest).map_err(|e| PkgError::Io {
        action: "create cache entry".to_string(),
        path: dest.to_path_buf(),
        source: e,
    })?;
    // The archive is written to a fresh file next to the staging directory, in
    // the user's own cache rather than a shared temp directory.
    let mut tmp_name = dest.as_os_str().to_os_string();
    tmp_name.push(".tar.gz");
    let tmp = PathBuf::from(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| PkgError::Io {
            action: "create download file".to_string(),
            path: tmp.clone(),
            source: e,
        })?;

    let dl = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--retry", "2", "-o"])
        .arg(&tmp)
        .arg(&url)
        .output();
    let dl = match dl {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(PkgError::GitNotFound(e));
        }
    };
    if !dl.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(PkgError::CloneFailed {
            url,
            reference: reference.to_string(),
            stderr: String::from_utf8_lossy(&dl.stderr).into_owned(),
        });
    }

    let ex = Command::new("tar")
        .arg("-xzf")
        .arg(&tmp)
        .arg("-C")
        .arg(dest)
        .arg("--strip-components=1")
        .output();
    let _ = std::fs::remove_file(&tmp);
    let ex = match ex {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_dir_all(dest);
            return Err(PkgError::GitNotFound(e));
        }
    };
    if !ex.status.success() {
        let stderr = String::from_utf8_lossy(&ex.stderr).into_owned();
        let _ = std::fs::remove_dir_all(dest);
        return Err(PkgError::CloneFailed {
            url,
            reference: reference.to_string(),
            stderr,
        });
    }
    Ok(())
}

/// True when `dir` exists and contains at least one entry.
fn is_populated(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => false,
    }
}

/// A `git` command that never prompts for credentials and checks files out
/// byte for byte, so a clone hashes the same as the tarball on every platform.
fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .args(["-c", "core.autocrlf=false", "-c", "core.eol=lf"]);
    cmd
}

/// Clone `url` at `reference` (a tag or branch) into `dest`.
///
/// This is the network seam: callers pass `https://<host>/<user>/<repo>`
/// for the real path, while tests pass a local repository path so the
/// clone never touches the network. The clone is shallow
/// (`--depth 1 --branch <reference>`). On success the cloned `.git`
/// directory is removed so the cache holds only working-tree content.
pub fn clone_from(url: &str, reference: &str, dest: &Path) -> Result<(), PkgError> {
    if !is_safe_ref(reference) {
        return Err(PkgError::InvalidRef {
            reference: reference.to_string(),
        });
    }
    prepare_clone_dest(dest)?;

    let output = git()
        .args(["clone", "-q", "--depth", "1", "--branch"])
        .arg(reference)
        .arg("--")
        .arg(url)
        .arg(dest)
        .output()
        .map_err(PkgError::GitNotFound)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        // git reports a missing tag or branch with this phrasing on the
        // clone path. Surface it as MissingRef so callers can be specific.
        if stderr.contains("Remote branch")
            || stderr.contains("not found in upstream")
            || stderr.contains("does not exist")
        {
            return Err(PkgError::MissingRef {
                reference: reference.to_string(),
                stderr,
            });
        }
        return Err(PkgError::CloneFailed {
            url: url.to_string(),
            reference: reference.to_string(),
            stderr,
        });
    }
    drop_git_dir(dest)
}

/// Fetch exactly `commit` from `url` into `dest` (a shallow fetch of one
/// commit, then a checkout), and drop the `.git` directory.
pub fn clone_commit(url: &str, commit: &str, dest: &Path) -> Result<(), PkgError> {
    if !is_commit_sha(commit) {
        return Err(PkgError::InvalidRef {
            reference: commit.to_string(),
        });
    }
    prepare_clone_dest(dest)?;
    let steps: [Vec<&std::ffi::OsStr>; 3] = [
        vec!["init".as_ref(), "-q".as_ref(), dest.as_os_str()],
        vec![
            "-C".as_ref(),
            dest.as_os_str(),
            "fetch".as_ref(),
            "-q".as_ref(),
            "--depth".as_ref(),
            "1".as_ref(),
            "--".as_ref(),
            url.as_ref(),
            commit.as_ref(),
        ],
        vec![
            "-C".as_ref(),
            dest.as_os_str(),
            "checkout".as_ref(),
            "-q".as_ref(),
            "FETCH_HEAD".as_ref(),
        ],
    ];
    for args in steps {
        let output = git().args(args).output().map_err(PkgError::GitNotFound)?;
        if !output.status.success() {
            return Err(PkgError::CloneFailed {
                url: url.to_string(),
                reference: commit.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
    }
    drop_git_dir(dest)
}

fn prepare_clone_dest(dest: &Path) -> Result<(), PkgError> {
    // Defense in depth: never create a cache directory through a parent
    // reference, even if a component validation upstream were bypassed.
    if dest
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(PkgError::UnsafeCachePath {
            path: dest.to_path_buf(),
        });
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| PkgError::Io {
            action: "create cache directory".to_string(),
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    Ok(())
}

fn drop_git_dir(dest: &Path) -> Result<(), PkgError> {
    let git_dir = dest.join(".git");
    if git_dir.exists() {
        std::fs::remove_dir_all(&git_dir).map_err(|e| PkgError::Io {
            action: "remove .git from cache entry".to_string(),
            path: git_dir,
            source: e,
        })?;
    }
    Ok(())
}

/// List remote refs as `(sha, refname)` pairs with `git ls-remote`.
fn ls_remote(
    host: &str,
    user: &str,
    repo: &str,
    args: &[&str],
) -> Result<Vec<(String, String)>, PkgError> {
    #[cfg(test)]
    {
        let _ = args;
        test_remote::refs(&format!("{}/{}/{}", host, user, repo)).ok_or_else(|| PkgError::Offline {
            what: "listing remote refs".to_string(),
        })
    }
    #[cfg(not(test))]
    {
        if offline() {
            return Err(PkgError::Offline {
                what: "listing remote refs".to_string(),
            });
        }
        let url = repo_url(host, user, repo);
        let output = git()
            .args(["ls-remote", "-q"])
            .args(args)
            .arg(&url)
            .output()
            .map_err(PkgError::GitNotFound)?;
        if !output.status.success() {
            return Err(PkgError::CloneFailed {
                url,
                reference: "ls-remote".to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(parse_ls_remote(&String::from_utf8_lossy(&output.stdout)))
    }
}

fn parse_ls_remote(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            let sha = sha.trim();
            is_commit_sha(sha).then(|| (sha.to_string(), name.trim().to_string()))
        })
        .collect()
}

/// Resolve `version` to the commit it currently names on the remote. A full
/// commit SHA resolves to itself. Returns `Ok(None)` when the remote cannot be
/// asked (offline, no git, network failure), so the caller can fall back to a
/// cache entry keyed on the ref alone; a remote that answers but lacks the ref
/// is an error.
pub fn resolve_commit(
    host: &str,
    user: &str,
    repo: &str,
    version: &str,
) -> Result<Option<String>, PkgError> {
    validate_request(host, user, repo, version, None)?;
    if is_commit_sha(version) {
        return Ok(Some(version.to_string()));
    }
    let refs = match ls_remote(host, user, repo, &[]) {
        Ok(refs) => refs,
        Err(_) => return Ok(None),
    };
    let find = |name: String| {
        refs.iter()
            .find(|(_, r)| *r == name)
            .map(|(sha, _)| sha.clone())
    };
    // A peeled annotated tag names the commit; the tag object itself does not.
    let sha = find(format!("refs/tags/{}^{{}}", version))
        .or_else(|| find(format!("refs/tags/{}", version)))
        .or_else(|| find(format!("refs/heads/{}", version)));
    match sha {
        Some(sha) => Ok(Some(sha)),
        None => Err(PkgError::MissingRef {
            reference: version.to_string(),
            stderr: format!(
                "{} has no tag or branch with that name",
                repo_url(host, user, repo)
            ),
        }),
    }
}

/// The newest semver release tag of `host/user/repo`. Stable releases win over
/// pre-releases; with only pre-releases, the newest of those is chosen.
pub fn latest_tag(host: &str, user: &str, repo: &str) -> Result<String, PkgError> {
    for name in [host, user, repo] {
        if !is_valid_repo_name(name) {
            return Err(PkgError::InvalidName {
                name: name.to_string(),
            });
        }
    }
    let refs = ls_remote(host, user, repo, &["--tags"])?;
    let tags = refs
        .iter()
        .filter_map(|(_, r)| r.strip_prefix("refs/tags/"))
        .filter(|t| !t.ends_with("^{}"));
    pick_latest_semver(tags).ok_or_else(|| PkgError::NoReleaseTags {
        url: repo_url(host, user, repo),
    })
}

/// A parsed `[v]MAJOR.MINOR.PATCH[-PRE][+BUILD]` tag.
#[derive(Debug, PartialEq, Eq)]
struct SemverTag {
    core: (u64, u64, u64),
    pre: Vec<String>,
}

impl SemverTag {
    fn parse(tag: &str) -> Option<SemverTag> {
        let rest = tag.strip_prefix('v').unwrap_or(tag);
        let rest = rest.split_once('+').map_or(rest, |(v, _)| v);
        let (core, pre) = match rest.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (rest, None),
        };
        let mut nums = core.split('.').map(|n| {
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| n.parse::<u64>().ok())
                .flatten()
        });
        let core = (nums.next()??, nums.next()??, nums.next()??);
        if nums.next().is_some() {
            return None;
        }
        let pre = match pre {
            Some("") => return None,
            Some(p) => p.split('.').map(str::to_string).collect(),
            None => Vec::new(),
        };
        Some(SemverTag { core, pre })
    }
}

impl Ord for SemverTag {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for SemverTag {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn pick_latest_semver<'a>(tags: impl Iterator<Item = &'a str>) -> Option<String> {
    let parsed: Vec<(SemverTag, &str)> = tags
        .filter(|t| is_safe_ref(t))
        .filter_map(|t| SemverTag::parse(t).map(|v| (v, t)))
        .collect();
    let any_stable = parsed.iter().any(|(v, _)| v.pre.is_empty());
    parsed
        .into_iter()
        .filter(|(v, _)| !any_stable || v.pre.is_empty())
        .max_by(|(a, ta), (b, tb)| a.cmp(b).then_with(|| tb.cmp(ta)))
        .map(|(_, t)| t.to_string())
}

/// Test double for the remote: a table of `(sha, refname)` lists keyed by
/// `host/user/repo`. A repository absent from the table behaves as an
/// unreachable remote.
#[cfg(test)]
pub(crate) mod test_remote {
    use std::collections::HashMap;
    use std::sync::Mutex;

    type RefTable = HashMap<String, Vec<(String, String)>>;

    static REFS: Mutex<Option<RefTable>> = Mutex::new(None);

    pub(crate) fn set(repo: &str, refs: &[(&str, &str)]) {
        let mut guard = REFS.lock().unwrap();
        guard.get_or_insert_with(HashMap::new).insert(
            repo.to_string(),
            refs.iter()
                .map(|(s, r)| (s.to_string(), r.to_string()))
                .collect(),
        );
    }

    pub(super) fn refs(repo: &str) -> Option<Vec<(String, String)>> {
        REFS.lock().unwrap().as_ref()?.get(repo).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn safe_cache_component_accepts_real_names_and_rejects_escapes() {
        // Real GitHub users, repos, and version refs, including a leading-dot
        // directory name (a normal segment, unlike `.`/`..`).
        for ok in [
            "martian56",
            "raven-http",
            "raven.rs",
            "v1.2.3",
            "v1.0.0-rc.1",
            "a_b",
            ".config",
        ] {
            assert!(is_safe_cache_component(ok), "should accept `{ok}`");
        }
        // Empty, current/parent refs, separators, a drive colon, and control
        // characters cannot be a single in-tree segment.
        for bad in [
            "", ".", "..", "a/b", "a\\b", "C:", "../x", "a\nb", "a\u{0}b",
        ] {
            assert!(!is_safe_cache_component(bad), "should reject `{bad:?}`");
        }
    }

    #[test]
    fn safe_ref_allows_slashed_branch_names() {
        // A branch ref may contain `/`; each segment must still be safe.
        for ok in ["v1.2.3", "feature/parser", "release/2.x", "fix/windows"] {
            assert!(is_safe_ref(ok), "should accept `{ok}`");
        }
        // A separator escape, an empty segment, or `..` is still rejected.
        for bad in [
            "",
            "../x",
            "a/../b",
            "feature/",
            "/leading",
            "a//b",
            "v0.5.0/../../../wingspan/tar.gz/v0.2.0",
            "-upload-pack=x",
            "a b",
            "a?b",
            "a#b\n",
            "a~1",
            "a^",
            "a:b",
            "x@{1}",
            ".hidden",
            "a/.b",
            "a.lock",
            "trailing.",
            "a\\b",
        ] {
            assert!(!is_safe_ref(bad), "should reject `{bad:?}`");
        }
    }

    #[test]
    fn repo_names_are_restricted() {
        for ok in ["martian56", "raven-http", "a.b_c", "X1"] {
            assert!(is_valid_repo_name(ok), "should accept `{ok}`");
        }
        for bad in [
            "",
            ".",
            "..",
            "wingspan@v0.2.0",
            "a?b",
            "a#b",
            "a b",
            "a%2Fb",
        ] {
            assert!(!is_valid_repo_name(bad), "should reject `{bad:?}`");
        }
    }

    #[test]
    fn fetch_rejects_an_unsafe_request_before_touching_the_cache() {
        let root = unique_temp("badreq");
        let err = fetch_in(&root, "github.com", "acme", "demo", "v1/../../x").unwrap_err();
        assert!(matches!(err, PkgError::InvalidRef { .. }), "got {err:?}");
        let err = fetch_in(&root, "github.com", "acme", "de mo", "v1").unwrap_err();
        assert!(matches!(err, PkgError::InvalidName { .. }), "got {err:?}");
        let err =
            fetch_pinned_in(&root, "github.com", "acme", "demo", "v1", Some("abc")).unwrap_err();
        assert!(matches!(err, PkgError::InvalidRef { .. }), "got {err:?}");
        assert!(!root.exists(), "nothing is created for a rejected request");
    }

    #[test]
    fn url_segments_are_percent_encoded() {
        assert_eq!(encode_url_segment("v1.0.0"), "v1.0.0");
        assert_eq!(encode_url_segment("a#b?c%"), "a%23b%3Fc%25");
    }

    #[test]
    fn commit_keyed_cache_dir_differs_from_ref_keyed() {
        let root = Path::new("/cache");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let dir = cache_dir_for(root, "github.com", "acme", "demo", "main", Some(sha));
        assert_eq!(
            dir.file_name().unwrap().to_str().unwrap(),
            format!("demo@main~{}", sha)
        );
        assert_ne!(
            dir,
            cache_dir_in(root, "github.com", "acme", "demo", "main")
        );
    }

    #[test]
    fn ls_remote_output_parses_and_resolves_refs() {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let sha_c = "c".repeat(40);
        let text = format!(
            "{a}\trefs/heads/main\n{b}\trefs/tags/v1.0.0\n{c}\trefs/tags/v1.0.0^{{}}\nbogus line\n",
            a = sha_a,
            b = sha_b,
            c = sha_c
        );
        let refs = parse_ls_remote(&text);
        assert_eq!(refs.len(), 3);

        test_remote::set(
            "github.com/acme/resolvecase",
            &[
                (&sha_a, "refs/heads/main"),
                (&sha_b, "refs/tags/v1.0.0"),
                (&sha_c, "refs/tags/v1.0.0^{}"),
            ],
        );
        let r = |v: &str| resolve_commit("github.com", "acme", "resolvecase", v);
        assert_eq!(r("main").unwrap(), Some(sha_a.clone()));
        // An annotated tag resolves to the commit it points at.
        assert_eq!(r("v1.0.0").unwrap(), Some(sha_c.clone()));
        assert!(matches!(r("nope"), Err(PkgError::MissingRef { .. })));
        // A full SHA needs no lookup; an unknown remote falls back to None.
        assert_eq!(r(&sha_b).unwrap(), Some(sha_b.clone()));
        assert_eq!(
            resolve_commit("github.com", "acme", "unreachable", "main").unwrap(),
            None
        );
    }

    #[test]
    fn latest_tag_prefers_the_newest_stable_semver() {
        let pick = |tags: &[&str]| pick_latest_semver(tags.iter().copied());
        assert_eq!(
            pick(&["v0.2.0", "v0.10.0", "v0.9.1", "nightly", "v1.0.0-rc.1"]),
            Some("v0.10.0".to_string())
        );
        assert_eq!(
            pick(&["v1.0.0-rc.1", "v1.0.0-rc.2", "v1.0.0-beta"]),
            Some("v1.0.0-rc.2".to_string())
        );
        assert_eq!(pick(&["1.2.3", "v1.2.4"]), Some("v1.2.4".to_string()));
        assert_eq!(pick(&["latest", "v1", "v1.2"]), None);

        test_remote::set(
            "github.com/acme/tagged",
            &[
                (
                    "1111111111111111111111111111111111111111",
                    "refs/tags/v0.1.0",
                ),
                (
                    "2222222222222222222222222222222222222222",
                    "refs/tags/v0.3.0",
                ),
                (
                    "3333333333333333333333333333333333333333",
                    "refs/tags/v0.3.0^{}",
                ),
            ],
        );
        assert_eq!(
            latest_tag("github.com", "acme", "tagged").unwrap(),
            "v0.3.0"
        );
        test_remote::set("github.com/acme/untagged", &[]);
        assert!(matches!(
            latest_tag("github.com", "acme", "untagged"),
            Err(PkgError::NoReleaseTags { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn remove_symlinks_drops_links_and_keeps_files() {
        use std::os::unix::fs::symlink;
        let root = unique_temp("symlinks");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.rv"), "x").unwrap();
        symlink("/etc/passwd", root.join("sub/link.rv")).unwrap();
        remove_symlinks(&root).unwrap();
        assert!(root.join("sub/a.rv").exists());
        assert!(std::fs::symlink_metadata(root.join("sub/link.rv")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_dir_encodes_a_slashed_version_into_one_component() {
        let root = Path::new("/cache");
        let dir = cache_dir_in(root, "github.com", "acme", "demo", "feature/parser");
        // The `@version` stays a single component: the slash is percent-encoded.
        assert_eq!(
            dir.file_name().unwrap().to_str().unwrap(),
            "demo@feature%2Fparser"
        );
        // A `%` in the ref is encoded first, so the mapping cannot collide.
        let pct = cache_dir_in(root, "github.com", "acme", "demo", "a%2Fb");
        assert_eq!(pct.file_name().unwrap().to_str().unwrap(), "demo@a%252Fb");
        // Characters that pass `git check-ref-format` but are forbidden in a
        // Windows filename are encoded too, so a Git-valid ref is a usable name.
        let win = cache_dir_in(root, "github.com", "acme", "demo", "feat<x>\"y|z?*");
        assert_eq!(
            win.file_name().unwrap().to_str().unwrap(),
            "demo@feat%3Cx%3E%22y%7Cz%3F%2A"
        );
    }

    #[test]
    fn clone_from_refuses_a_parent_reference_in_the_dest() {
        let dest = Path::new("cache/github.com/../../escape@v1");
        let err = clone_from("https://example.invalid", "v1", dest)
            .expect_err("must reject a `..` cache path");
        assert!(
            matches!(err, PkgError::UnsafeCachePath { .. }),
            "got {err:?}"
        );
    }

    fn unique_temp(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut root = std::env::temp_dir();
        root.push(format!(
            "rvpm-pkg-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        root
    }

    #[test]
    fn cache_dir_layout() {
        std::env::set_var("RVPM_CACHE_DIR", "/tmp/rvpm-test-root");
        let dir = cache_dir("github.com", "acme", "json", "v1.0.0");
        std::env::remove_var("RVPM_CACHE_DIR");
        assert!(dir.ends_with("github.com/acme/json@v1.0.0"));
    }

    #[test]
    fn promote_moves_staging_into_place() {
        let root = unique_temp("promote");
        let dest = root.join("github.com/acme/foo@v1.0.0");
        let staging = staging_dir(&dest);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("lib.rv"), "fun foo() {}\n").unwrap();

        promote(&staging, &dest).expect("promote");

        assert!(is_populated(&dest), "dest is populated after promote");
        assert!(!staging.exists(), "staging is consumed by the rename");
        assert_eq!(
            std::fs::read_to_string(dest.join("lib.rv")).unwrap(),
            "fun foo() {}\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promote_keeps_existing_entry_on_race() {
        let root = unique_temp("promoterace");
        let dest = root.join("github.com/acme/foo@v1.0.0");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("winner.rv"), "winner\n").unwrap();
        let staging = staging_dir(&dest);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("loser.rv"), "loser\n").unwrap();

        promote(&staging, &dest).expect("promote");

        assert!(dest.join("winner.rv").exists(), "existing entry is kept");
        assert!(
            !dest.join("loser.rv").exists(),
            "staging copy is discarded on a race"
        );
        assert!(!staging.exists(), "staging is cleaned up");
        let _ = std::fs::remove_dir_all(&root);
    }
}
