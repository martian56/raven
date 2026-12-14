//! File metadata, permissions, links, glob, recursive copy and move, temp
//! files, `which`, and disk usage for std.fs, std.path, std.glob, std.shutil,
//! and std.tempfile. Errors go through the shared fs last-error slot.

use crate::object;
use crate::{env_name, fs_path, fs_record, raven_random_entropy};
use std::io;
use std::path::{Path, PathBuf};

fn out_str(s: &str) -> *mut object::String {
    object::raven_string_from_bytes(s.as_ptr(), s.len())
}

fn slashes(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s
    }
}

fn millis(t: io::Result<std::time::SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(-1)
}

#[cfg(unix)]
fn mode_of(m: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::PermissionsExt;
    i64::from(m.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(m: &std::fs::Metadata) -> i64 {
    let base = if m.is_dir() { 0o755 } else { 0o644 };
    if m.permissions().readonly() {
        base & !0o222
    } else {
        base
    }
}

/// `size;modified;accessed;created;mode;kind;readonly` for `path`, times in
/// milliseconds since the epoch (-1 when the platform does not record one),
/// kind one of `f`, `d`, `l`, `o`. `follow` false reports on a link itself.
#[no_mangle]
pub extern "C" fn raven_fs_stat(path: *const object::String, follow: bool) -> *mut object::String {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let p = path?;
        let m = if follow {
            std::fs::metadata(&p)?
        } else {
            std::fs::symlink_metadata(&p)?
        };
        let ft = m.file_type();
        let kind = if ft.is_symlink() {
            'l'
        } else if ft.is_dir() {
            'd'
        } else if ft.is_file() {
            'f'
        } else {
            'o'
        };
        Ok(format!(
            "{};{};{};{};{};{};{}",
            m.len(),
            millis(m.modified()),
            millis(m.accessed()),
            millis(m.created()),
            mode_of(&m),
            kind,
            u8::from(m.permissions().readonly())
        ))
    });
    out_str(&fs_record(result).unwrap_or_default())
}

/// Create the directory `path`; its parent must exist.
#[no_mangle]
pub extern "C" fn raven_fs_mkdir(path: *const object::String) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| std::fs::create_dir(path?));
    fs_record(result).is_some()
}

/// Create `path` when missing, otherwise set its modification time to now.
#[no_mangle]
pub extern "C" fn raven_fs_touch(path: *const object::String) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path?)?;
        f.set_modified(std::time::SystemTime::now())
    });
    fs_record(result).is_some()
}

/// Set the permission bits of `path`. Off Unix only the write bits matter:
/// clearing all of them makes the file read-only.
#[no_mangle]
pub extern "C" fn raven_fs_set_mode(path: *const object::String, mode: i64) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let p = path?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode as u32))
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&p)?.permissions();
            perms.set_readonly(mode & 0o222 == 0);
            std::fs::set_permissions(&p, perms)
        }
    });
    fs_record(result).is_some()
}

#[no_mangle]
pub extern "C" fn raven_fs_set_readonly(path: *const object::String, readonly: bool) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let p = path?;
        let mut perms = std::fs::metadata(&p)?.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = perms.mode();
            perms.set_mode(if readonly {
                mode & !0o222
            } else {
                mode | 0o200
            });
        }
        #[cfg(not(unix))]
        perms.set_readonly(readonly);
        std::fs::set_permissions(&p, perms)
    });
    fs_record(result).is_some()
}

fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link.parent().unwrap_or(Path::new(".")).join(target)
    };
    symlink_kind(target, link, resolved.is_dir())
}

/// Create a link; `dir` picks a directory link on Windows, where the two
/// kinds differ.
#[cfg_attr(unix, allow(unused_variables))]
fn symlink_kind(target: &Path, link: &Path, dir: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

/// An error when `src` and `dst` name the same existing file.
fn not_same_file(src: &Path, dst: &Path) -> io::Result<()> {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
        if a == b {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source and destination are the same file",
            ));
        }
    }
    Ok(())
}

/// Create a symbolic link at `link` pointing to `target`.
#[no_mangle]
pub extern "C" fn raven_fs_symlink(
    target: *const object::String,
    link: *const object::String,
) -> bool {
    let (target, link) = (fs_path(target), fs_path(link));
    let result = crate::gc::blocking(|| make_symlink(Path::new(&target?), Path::new(&link?)));
    fs_record(result).is_some()
}

#[no_mangle]
pub extern "C" fn raven_fs_read_link(path: *const object::String) -> *mut object::String {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| std::fs::read_link(path?).map(|p| slashes(&p)));
    out_str(&fs_record(result).unwrap_or_default())
}

/// The absolute path with links resolved. On Windows the `\\?\` prefix is
/// dropped and separators become `/`.
fn canonical(p: &str) -> io::Result<String> {
    let full = std::fs::canonicalize(p)?;
    let s = full.to_string_lossy().into_owned();
    if cfg!(windows) {
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s
        };
        return Ok(s.replace('\\', "/"));
    }
    Ok(s)
}

#[no_mangle]
pub extern "C" fn raven_fs_canonicalize(path: *const object::String) -> *mut object::String {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| canonical(&path?));
    out_str(&fs_record(result).unwrap_or_default())
}

/// Copy the file `src` to `dst` with its permission bits. Returns the bytes
/// copied, 0 with the last error set on failure.
#[no_mangle]
pub extern "C" fn raven_fs_copy_file(
    src: *const object::String,
    dst: *const object::String,
) -> i64 {
    let (src, dst) = (fs_path(src), fs_path(dst));
    let result = crate::gc::blocking(|| {
        let (src, dst) = (src?, dst?);
        not_same_file(Path::new(&src), Path::new(&dst))?;
        std::fs::copy(src, dst)
    });
    fs_record(result).map(|n| n as i64).unwrap_or(0)
}

/// Copy the contents of `src` into the existing directory `dst`.
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(src)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = std::fs::read_link(&from)?;
            symlink_kind(&target, &to, from.is_dir())?;
        } else if ft.is_dir() {
            std::fs::create_dir(&to)?;
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Create `dst` (which must not exist) for a copy of `src`, refusing a
/// destination inside the source.
fn start_tree_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    if std::fs::canonicalize(parent)?.starts_with(std::fs::canonicalize(src)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination is inside the source",
        ));
    }
    std::fs::create_dir(dst)
}

fn cross_device(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::CrossesDevices
        || (cfg!(unix) && e.raw_os_error() == Some(18))
        || (cfg!(windows) && e.raw_os_error() == Some(17))
}

/// Copy the directory `src` and everything below it to `dst`. Links are
/// copied as links, so a link that points back up the tree is not followed.
#[no_mangle]
pub extern "C" fn raven_fs_copy_tree(
    src: *const object::String,
    dst: *const object::String,
) -> bool {
    let (src, dst) = (fs_path(src), fs_path(dst));
    let result = crate::gc::blocking(|| {
        let (src, dst) = (src?, dst?);
        let (src, dst) = (Path::new(&src), Path::new(&dst));
        if !src.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not a directory"));
        }
        start_tree_copy(src, dst)?;
        copy_tree(src, dst)
    });
    fs_record(result).is_some()
}

/// Move `src` to `dst`: a rename, or a copy and delete when they are on
/// different volumes. A `dst` that is a directory receives `src` inside it.
#[no_mangle]
pub extern "C" fn raven_fs_move(
    src: *const object::String,
    dst: *const object::String,
) -> *mut object::String {
    let (src, dst) = (fs_path(src), fs_path(dst));
    let result = crate::gc::blocking(|| {
        let (src, dst) = (PathBuf::from(src?), PathBuf::from(dst?));
        let mut dst = dst;
        if dst.is_dir() {
            if let Some(name) = src.file_name() {
                dst = dst.join(name);
            }
        }
        if let Err(e) = std::fs::rename(&src, &dst) {
            if !cross_device(&e) {
                return Err(e);
            }
            let meta = std::fs::symlink_metadata(&src)?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&src)?;
                let dir = src.is_dir();
                symlink_kind(&target, &dst, dir)?;
                // Windows removes a directory link as a directory.
                if cfg!(windows) && dir {
                    std::fs::remove_dir(&src)?;
                } else {
                    std::fs::remove_file(&src)?;
                }
            } else if meta.is_dir() {
                start_tree_copy(&src, &dst)?;
                copy_tree(&src, &dst)?;
                std::fs::remove_dir_all(&src)?;
            } else {
                if dst.exists() {
                    not_same_file(&src, &dst)?;
                }
                std::fs::copy(&src, &dst)?;
                std::fs::remove_file(&src)?;
            }
        }
        Ok(slashes(&dst))
    });
    out_str(&fs_record(result).unwrap_or_default())
}

/// Remove a directory tree without following links inside it. A link to a
/// directory is removed, never descended.
#[no_mangle]
pub extern "C" fn raven_fs_remove_tree(path: *const object::String) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let p = path?;
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a directory",
            ));
        }
        std::fs::remove_dir_all(&p)
    });
    fs_record(result).is_some()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn class_match(class: &[char], c: char, fold: bool) -> Option<(bool, usize)> {
    // `class` starts after `[`. Returns whether `c` matched and how many
    // pattern chars the class used, or None for an unterminated class.
    let mut i = 0;
    let negate = matches!(class.first(), Some('!') | Some('^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    let norm = |x: char| if fold { lower(x) } else { x };
    let c = norm(c);
    while i < class.len() {
        let lo = class[i];
        if lo == ']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        if i + 2 < class.len() && class[i + 1] == '-' && class[i + 2] != ']' {
            let hi = class[i + 2];
            if norm(lo) <= c && c <= norm(hi) {
                matched = true;
            }
            i += 3;
        } else {
            if norm(lo) == c {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

/// Shell-style match of a whole name: `*`, `?`, `[abc]`, `[!a-z]`.
pub(crate) fn fnmatch(name: &str, pattern: &str, fold: bool) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    let eq = |a: char, b: char| a == b || (fold && lower(a) == lower(b));
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ni));
                    pi += 1;
                    continue;
                }
                '?' => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((ok, used)) = class_match(&p[pi + 1..], n[ni], fold) {
                        if ok {
                            ni += 1;
                            pi += 1 + used;
                            continue;
                        }
                    } else if n[ni] == '[' {
                        ni += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if eq(c, n[ni]) => {
                    ni += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, sn)) => {
                pi = sp + 1;
                ni = sn + 1;
                star = Some((sp, sn + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[no_mangle]
pub extern "C" fn raven_fs_fnmatch(
    name: *const object::String,
    pattern: *const object::String,
    fold: bool,
) -> bool {
    match (env_name(name), env_name(pattern)) {
        (Some(n), Some(p)) => fnmatch(n, p, fold),
        _ => false,
    }
}

fn has_magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Split off the root of `pattern` (`/`, `C:/`, `//server/share/`) and the
/// literal directories that follow, up to the first component with a
/// wildcard.
fn glob_split(pattern: &str) -> (String, Vec<String>) {
    let mut root = String::new();
    let mut rest = pattern;
    if cfg!(windows) {
        let b = pattern.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            root.push_str(&pattern[..2]);
            rest = &pattern[2..];
        }
    }
    if cfg!(windows)
        && root.is_empty()
        && rest.len() > 2
        && rest.starts_with(is_sep)
        && rest[1..].starts_with(is_sep)
    {
        // `//server/share/`: the share is part of the root.
        let mut parts = rest[2..].splitn(3, is_sep);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        // The root is never a pattern, so undo any escaping of it.
        let plain = |x: &str| {
            x.replace("[[]", "[")
                .replace("[*]", "*")
                .replace("[?]", "?")
        };
        root = format!("//{}/{}/", plain(server), plain(share));
        rest = parts.next().unwrap_or("");
    } else if rest.starts_with(is_sep) {
        root.push('/');
        rest = rest.trim_start_matches(is_sep);
    }
    let mut comps: Vec<String> = Vec::new();
    for c in rest.split(is_sep).filter(|c| !c.is_empty()) {
        // `**/**` matches what one `**` does; scanning it twice is waste.
        if c == "**" && comps.last().is_some_and(|l| l == "**") {
            continue;
        }
        comps.push(c.to_string());
    }
    (root, comps)
}

fn join_display(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn sorted_entries(dir: &Path) -> Vec<(String, bool, bool)> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, bool, bool)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let ft = e.file_type().ok()?;
            let is_link = ft.is_symlink();
            let is_dir = if is_link {
                e.path().is_dir()
            } else {
                ft.is_dir()
            };
            Some((name, is_dir, is_link))
        })
        .collect();
    out.sort();
    out
}

struct Glob {
    fold: bool,
    out: Vec<String>,
    seen: std::collections::HashSet<String>,
}

impl Glob {
    fn push(&mut self, s: String) {
        if !s.is_empty() && self.seen.insert(s.clone()) {
            self.out.push(s);
        }
    }

    fn walk(&mut self, dir: &Path, shown: &str, comps: &[String], want_dir: bool) {
        let Some((comp, rest)) = comps.split_first() else {
            if !want_dir || dir.is_dir() {
                self.push(shown.to_string());
            }
            return;
        };
        if comp == "**" {
            // Zero directories, then one more level for each subdirectory.
            // Links to directories are not descended, so a cycle cannot loop.
            self.walk(dir, shown, rest, want_dir);
            for (name, is_dir, is_link) in sorted_entries(dir) {
                if name.starts_with('.') {
                    continue;
                }
                if rest.is_empty() && !is_dir && !want_dir {
                    self.push(join_display(shown, &name));
                }
                if is_dir && !is_link {
                    self.walk(
                        &dir.join(&name),
                        &join_display(shown, &name),
                        comps,
                        want_dir,
                    );
                } else if is_dir && rest.is_empty() {
                    self.push(join_display(shown, &name));
                }
            }
            return;
        }
        if !has_magic(comp) {
            let next = dir.join(comp);
            let exists = std::fs::symlink_metadata(&next).is_ok();
            if exists && (rest.is_empty() || next.is_dir()) {
                self.walk(&next, &join_display(shown, comp), rest, want_dir);
            }
            return;
        }
        for (name, is_dir, _) in sorted_entries(dir) {
            if name.starts_with('.') && !comp.starts_with('.') {
                continue;
            }
            if !fnmatch(&name, comp, self.fold) {
                continue;
            }
            if rest.is_empty() {
                if !want_dir || is_dir {
                    self.push(join_display(shown, &name));
                }
            } else if is_dir {
                self.walk(
                    &dir.join(&name),
                    &join_display(shown, &name),
                    rest,
                    want_dir,
                );
            }
        }
    }
}

/// Paths matching `pattern`, NUL-joined. `**` matches any number of
/// directories; names starting with `.` match only a pattern that starts
/// with `.`. A pattern ending in `/` matches directories only.
pub(crate) fn glob(pattern: &str) -> Vec<String> {
    let want_dir = pattern.ends_with(is_sep);
    let (root, comps) = glob_split(pattern);
    let mut g = Glob {
        fold: cfg!(windows),
        out: Vec::new(),
        seen: Default::default(),
    };
    let start = if root.is_empty() {
        PathBuf::new()
    } else {
        PathBuf::from(&root)
    };
    if comps.is_empty() {
        if !root.is_empty() && start.exists() {
            g.push(root);
        }
        return g.out;
    }
    g.walk(&start, &root, &comps, want_dir);
    g.out
}

#[no_mangle]
pub extern "C" fn raven_fs_glob(pattern: *const object::String) -> *mut object::String {
    let Some(p) = env_name(pattern) else {
        return out_str("");
    };
    let found = crate::gc::blocking(|| glob(p));
    out_str(&found.join("\0"))
}

/// A temp name prefix or suffix must not reach outside its directory.
pub(crate) fn check_name_part(part: &str) -> io::Result<()> {
    if part.contains(['/', '\\']) || part == ".." {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prefix and suffix must not contain a path separator",
        ));
    }
    Ok(())
}

/// Remove the empty directory `path`.
#[no_mangle]
pub extern "C" fn raven_fs_rmdir(path: *const object::String) -> bool {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| std::fs::remove_dir(path?));
    fs_record(result).is_some()
}

/// Create a new empty file in `dir` (the temp directory when empty) named
/// `prefix`, a random tag, then `suffix`, and return its path.
#[no_mangle]
pub extern "C" fn raven_fs_temp_file(
    dir: *const object::String,
    prefix: *const object::String,
    suffix: *const object::String,
) -> *mut object::String {
    let (dir, prefix, suffix) = (fs_path(dir), fs_path(prefix), fs_path(suffix));
    let result = crate::gc::blocking(|| -> io::Result<String> {
        let (dir, prefix, suffix) = (dir?, prefix?, suffix?);
        check_name_part(&prefix)?;
        check_name_part(&suffix)?;
        let base = if dir.is_empty() {
            std::env::temp_dir()
        } else {
            PathBuf::from(dir)
        };
        for _ in 0..32 {
            let tag = raven_random_entropy() as u64;
            let path = base.join(format!("{prefix}{tag:016x}{suffix}"));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            match opts.open(&path) {
                Ok(_) => return Ok(path.to_string_lossy().into_owned()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused temp file name",
        ))
    });
    out_str(&fs_record(result).unwrap_or_default())
}

fn executable(p: &Path) -> bool {
    let Ok(m) = std::fs::metadata(p) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    m.is_file()
}

/// The full path of the program `name` found on `PATH` (with `PATHEXT` on
/// Windows), or "" when it is not found.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let exts: Vec<String> = if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut v = vec![String::new()];
        v.extend(
            pathext
                .split(';')
                .filter(|e| !e.is_empty())
                .map(str::to_string),
        );
        v
    } else {
        vec![String::new()]
    };
    let candidates = |base: PathBuf| -> Option<PathBuf> {
        exts.iter()
            .map(|e| {
                let mut s = base.clone().into_os_string();
                s.push(e);
                PathBuf::from(s)
            })
            .find(|p| executable(p))
    };
    if name.contains(is_sep) {
        return candidates(PathBuf::from(name));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| !d.as_os_str().is_empty())
        .find_map(|d| candidates(d.join(name)))
}

#[no_mangle]
pub extern "C" fn raven_fs_which(name: *const object::String) -> *mut object::String {
    let found = env_name(name)
        .and_then(|n| crate::gc::blocking(|| which(n)))
        .map(|p| slashes(&p))
        .unwrap_or_default();
    out_str(&found)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn disk_usage(p: &str) -> io::Result<(u64, u64)> {
    let c = std::ffi::CString::new(p)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let frag = st.f_frsize as u64;
    Ok((st.f_blocks as u64 * frag, st.f_bavail as u64 * frag))
}

#[cfg(windows)]
fn disk_usage(p: &str) -> io::Result<(u64, u64)> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = std::ffi::OsStr::new(p)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and the out pointers are valid.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((total, avail))
}

/// `total;free` bytes of the volume holding `path`, free counting only
/// what this user may use.
#[no_mangle]
pub extern "C" fn raven_fs_disk_usage(path: *const object::String) -> *mut object::String {
    let path = fs_path(path);
    let result = crate::gc::blocking(|| {
        let (total, free) = disk_usage(&path?)?;
        Ok(format!("{total};{free}"))
    });
    out_str(&fs_record(result).unwrap_or_default())
}

/// The user's home directory with `/` separators, or "" when unknown.
#[no_mangle]
pub extern "C" fn raven_env_home_dir() -> *mut object::String {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var(var).unwrap_or_default();
    let home = if cfg!(windows) {
        home.replace('\\', "/")
    } else {
        home
    };
    out_str(&home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_basics() {
        assert!(fnmatch("main.rv", "*.rv", false));
        assert!(!fnmatch("main.rs", "*.rv", false));
        assert!(fnmatch("a1", "a?", false));
        assert!(fnmatch("b", "[abc]", false));
        assert!(!fnmatch("d", "[abc]", false));
        assert!(fnmatch("d", "[!abc]", false));
        assert!(fnmatch("m", "[a-z]", false));
        assert!(fnmatch("MAIN.RV", "*.rv", true));
        assert!(!fnmatch("MAIN.RV", "*.rv", false));
        assert!(fnmatch("", "*", false));
        assert!(fnmatch("abcabc", "*abc", false));
        assert!(fnmatch("[x", "[x", false));
        assert!(fnmatch("Ä.TXT", "ä.txt", true));
        assert!(fnmatch("data[old]", "data[[]old]", false));
    }

    #[test]
    fn glob_walks_a_tree() {
        let base =
            std::env::temp_dir().join(format!("raven-glob-{}", raven_random_entropy() as u64));
        std::fs::create_dir_all(base.join("src/sub")).unwrap();
        std::fs::write(base.join("src/a.rv"), "").unwrap();
        std::fs::write(base.join("src/sub/b.rv"), "").unwrap();
        std::fs::write(base.join("src/sub/c.txt"), "").unwrap();
        std::fs::write(base.join("src/.hidden.rv"), "").unwrap();
        let root = slashes(&base);
        let rel = |v: Vec<String>| -> Vec<String> {
            v.into_iter()
                .map(|s| s.trim_start_matches(&format!("{root}/")).to_string())
                .collect()
        };
        assert_eq!(rel(glob(&format!("{root}/src/*.rv"))), vec!["src/a.rv"]);
        assert_eq!(
            rel(glob(&format!("{root}/src/**/*.rv"))),
            vec!["src/a.rv", "src/sub/b.rv"]
        );
        assert_eq!(rel(glob(&format!("{root}/*/"))), vec!["src"]);
        assert_eq!(
            rel(glob(&format!("{root}/src/**/**/*.rv"))),
            vec!["src/a.rv", "src/sub/b.rv"]
        );
        let src = base.join("src");
        assert!(start_tree_copy(&src, &src.join("sub/inner")).is_err());
        start_tree_copy(&src, &base.join("copy")).unwrap();
        copy_tree(&src, &base.join("copy")).unwrap();
        assert!(base.join("copy/sub/b.rv").is_file());
        assert!(start_tree_copy(&src, &base.join("copy")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
