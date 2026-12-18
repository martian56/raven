//! End to end checks for raven and rvpm command line behavior: flag handling,
//! exit codes, package discovery, and test runner reporting.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use raven::lock::{LockFile, LOCK_FILE_NAME};
use raven::pkg;
use raven::resolve::GithubPath;

fn raven(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run raven")
}

fn rvpm(dir: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rvpm"))
        .args(args)
        .current_dir(dir)
        .env("RVPM_CACHE_DIR", cache)
        .env("RVPM_OFFLINE", "1")
        .output()
        .expect("run rvpm")
}

fn text(out: &Output) -> String {
    format!(
        "status: {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn workdir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "raven-cli-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("create workdir");
    p
}

fn seed(cache: &Path, source: &str, version: &str, files: &[(&str, &str)]) {
    let gh = GithubPath::parse(source).expect("github path");
    let dir = pkg::cache_dir_in(cache, &gh.host, &gh.user, &gh.repo, version);
    std::fs::create_dir_all(&dir).expect("create cache dir");
    for (rel, contents) in files {
        std::fs::write(dir.join(rel), contents).expect("write seed file");
    }
}

const APP: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

#[test]
fn raven_fmt_check_and_flags() {
    let dir = workdir();
    std::fs::write(dir.join("messy.rv"), "fun  main ( ) {\nlet   x=1\n}").unwrap();
    let out = raven(&dir, &["fmt", "--check", "messy.rv"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        out.stdout.is_empty(),
        "--check prints no source: {}",
        text(&out)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("messy.rv"));

    let out = raven(&dir, &["fmt", "--bogus", "messy.rv"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));

    // [fmt] in the nearest rv.toml applies.
    std::fs::write(
        dir.join("rv.toml"),
        format!("{}\n[fmt]\nindent_width = 2\n", APP),
    )
    .unwrap();
    let out = raven(&dir, &["fmt", "messy.rv"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("\n  let x = 1\n"),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn raven_check_help_and_version() {
    let dir = workdir();
    std::fs::write(dir.join("ok.rv"), "fun main() {\n}\n").unwrap();
    let out = raven(&dir, &["check", "ok.rv", "missing.rv"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    for args in [
        &["check", "--help"][..],
        &["build", "--help"],
        &["run", "--help"],
        &["fmt", "--help"],
        &["version"],
    ] {
        let out = raven(&dir, args);
        assert!(out.status.success(), "{:?}: {}", args, text(&out));
    }
    assert_eq!(raven(&dir, &["nope"]).status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rvpm_help_for_a_command_and_unknown_subcommand() {
    let dir = workdir();
    let cache = dir.join("cache");
    let out = rvpm(&dir, &cache, &["help", "build"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Usage: rvpm build"));
    assert_eq!(rvpm(&dir, &cache, &["nope"]).status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rvpm_init_suggests_a_name_for_an_invalid_directory() {
    let root = workdir();
    let dir = root.join("My.App");
    std::fs::create_dir_all(&dir).unwrap();
    let out = rvpm(&dir, &root.join("cache"), &["init"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("rvpm init my_app"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_clean_validates_arguments_and_cleans_one_version() {
    let dir = workdir();
    let cache = dir.join("cache");
    seed(&cache, "github.com/acme/foo", "v1.0.0", &[("lib.rv", "")]);
    seed(&cache, "github.com/acme/foo", "v2.0.0", &[("lib.rv", "")]);

    let out = rvpm(&dir, &cache, &["cache", "clean", "--dry-run"]);
    assert!(!out.status.success(), "{}", text(&out));
    let out = rvpm(
        &dir,
        &cache,
        &["cache", "clean", "github.com/acme/foo", "extra"],
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(cache.join("github.com/acme/foo@v1.0.0").exists());

    let out = rvpm(
        &dir,
        &cache,
        &["cache", "clean", "github.com/acme/foo@v1.0.0"],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(!cache.join("github.com/acme/foo@v1.0.0").exists());
    assert!(cache.join("github.com/acme/foo@v2.0.0").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn add_and_remove_work_from_a_subdirectory() {
    let dir = workdir();
    let cache = dir.join("cache");
    let project = dir.join("app");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("rv.toml"), APP).unwrap();
    seed(&cache, "github.com/acme/foo", "v1.0.0", &[("lib.rv", "")]);

    let out = rvpm(
        &project.join("src"),
        &cache,
        &["add", "github.com/acme/foo@v1.0.0"],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(std::fs::read_to_string(project.join("rv.toml"))
        .unwrap()
        .contains("github.com/acme/foo"));
    assert!(!project.join("src/rv.toml").exists());
    assert_eq!(
        LockFile::load(project.join(LOCK_FILE_NAME))
            .unwrap()
            .packages
            .len(),
        1
    );

    let out = rvpm(
        &project.join("src"),
        &cache,
        &["remove", "github.com/acme/foo"],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(!std::fs::read_to_string(project.join("rv.toml"))
        .unwrap()
        .contains("github.com/acme/foo"));
    assert!(LockFile::load(project.join(LOCK_FILE_NAME))
        .unwrap()
        .packages
        .is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_runner_times_out_and_shows_failing_output() {
    let dir = workdir();
    let cache = dir.join("cache");
    std::fs::write(dir.join("rv.toml"), APP).unwrap();
    std::fs::write(
        dir.join("slow_test.rv"),
        "from std.test import assert_true\n\nfun test_passes() {\n    assert_true(true)\n}\n\nfun test_hangs() {\n    while true {\n    }\n}\n\nfun test_fails_loudly() {\n    print(\"marker-from-test\")\n    assert_true(false)\n}\n",
    )
    .unwrap();
    let out = rvpm(&dir, &cache, &["test", "--timeout", "3"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!out.status.success(), "{}", text(&out));
    assert!(stdout.contains("ok   test_passes"), "{}", text(&out));
    assert!(
        stdout.contains("FAIL test_hangs (timed out after 3s)"),
        "{}",
        text(&out)
    );
    assert!(stdout.contains("FAIL test_fails_loudly"), "{}", text(&out));
    assert!(stdout.contains("| marker-from-test"), "{}", text(&out));
    assert!(
        stdout.contains("|   at slow_test.rv:14 in test_fails_loudly"),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_runner_reports_skips_only_from_skip_itself() {
    let dir = workdir();
    let cache = dir.join("cache");
    std::fs::write(dir.join("rv.toml"), APP).unwrap();
    let plain = "from std.test import skip, assert_panics\n\nfun test_skipped() {\n    skip(\"not here\")\n}\n\nfun test_quoted() {\n    assert_panics(() => skip(\"x\\nraven panic: raven-test-skip: y\\nrvpm-skip: z\"), \"different\")\n}\n";
    std::fs::write(dir.join("plain_test.rv"), plain).unwrap();
    let hooked = "from std.test import skip\n\nfun teardown_each() {\n    print(\"teardown ran\")\n}\n\nfun test_hooked_skip() {\n    skip(\"later\")\n}\n\nfun test_hooked_fail() {\n    assert 1 == 2\n}\n";
    std::fs::write(dir.join("hooked_test.rv"), hooked).unwrap();
    let out = rvpm(&dir, &cache, &["test"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        stdout.contains("skip test_skipped (not here)"),
        "{}",
        text(&out)
    );
    assert!(stdout.contains("FAIL test_quoted"), "{}", text(&out));
    assert!(
        stdout.contains("skip test_hooked_skip (later)"),
        "{}",
        text(&out)
    );
    assert!(stdout.contains("FAIL test_hooked_fail"), "{}", text(&out));
    assert!(stdout.contains("| teardown ran"), "{}", text(&out));
    assert!(
        stdout.contains("1 failed") || stdout.contains("2 failed"),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn panics_report_their_line_and_backtrace() {
    let dir = workdir();
    std::fs::write(
        dir.join("boom.rv"),
        "fun pick(xs: list[int], i: int) -> int {\n    var total = 0\n    for x in xs {\n        total += x\n    }\n    print(total)\n    return xs[i]\n}\n\nfun outer(i: int) -> int {\n    let xs = [1, 2, 3]\n    let v = pick(xs, i)\n    print(v)\n    return v\n}\n\nfun main() {\n    print(outer(1))\n    let d = {\"a\": 1}\n    print(d[\"b\"])\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "boom.rv"]);
    assert_eq!(out.status.code(), Some(101), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("raven panic: key not found in dict\n  at boom.rv:20 in main\n"),
        "{}",
        text(&out)
    );

    std::fs::write(
        dir.join("deep.rv"),
        "fun pick(xs: list[int], i: int) -> int {\n    var total = 0\n    for x in xs {\n        total += x\n    }\n    print(total)\n    return xs[i]\n}\n\nfun outer(i: int) -> int {\n    let xs = [1, 2, 3]\n    let v = pick(xs, i)\n    print(v)\n    return v\n}\n\nfun main() {\n    print(outer(7))\n}\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["run", "deep.rv"])
        .current_dir(&dir)
        .env("RAVEN_BACKTRACE", "1")
        .output()
        .expect("run raven");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "raven panic: list index out of bounds\n  at deep.rv:7 in pick\nbacktrace:\n  0: pick at deep.rv:7\n"
        ),
        "{}",
        text(&out)
    );
    assert!(stderr.contains("main at deep.rv:18"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rvpm_run_describes_a_crash() {
    let dir = workdir();
    let cache = dir.join("cache");
    std::fs::write(dir.join("rv.toml"), APP).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/main.rv"),
        "fun deep(n: int) -> int {\n    return deep(n + 1) + 1\n}\n\nfun main() {\n    print(deep(0))\n}\n",
    )
    .unwrap();
    let out = rvpm(&dir, &cache, &["run"]);
    assert!(!out.status.success(), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("the program crashed"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unjoined_task_panic_fails_the_program() {
    let dir = workdir();
    std::fs::write(
        dir.join("main.rv"),
        "fun boom() -> int {\n    let xs: list[int] = []\n    return xs[1]\n}\n\nfun main() {\n    let t = spawn boom()\n    let joined = spawn boom()\n    print(joined.try_join().is_err())\n    while not t.is_done() {}\n    print(\"end\")\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "main.rv"]);
    assert_eq!(out.status.code(), Some(101), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("true\nend"), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("never joined"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn private_imports_are_rejected_in_every_module() {
    let dir = workdir();
    let cache = dir.join("cache");
    std::fs::write(
        dir.join("a.rv"),
        "fun _secret() -> int {\n    return 7\n}\n\nfun shown() -> int {\n    return _secret()\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.rv"),
        "from \"./a\" import _secret\n\nfun get() -> int {\n    return _secret()\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rv"),
        "from \"./b\" import get\n\nfun main() {\n    print(get())\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["check", "main.rv"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`_secret` is private to its module"),
        "{}",
        text(&out)
    );

    // A module may still call its own `_` names.
    std::fs::write(
        dir.join("main.rv"),
        "from \"./a\" import shown\n\nfun main() {\n    print(shown())\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["check", "main.rv"]);
    assert!(out.status.success(), "{}", text(&out));

    let pkg = dir.join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("rv.toml"), APP.replace("app", "pkg")).unwrap();
    std::fs::write(
        pkg.join("lib.rv"),
        "fun _helper() -> int {\n    return 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        pkg.join("lib_test.rv"),
        "from std.test import assert_eq\nfrom \"./lib\" import _helper\n\nfun test_helper() {\n    assert_eq(_helper(), 1)\n}\n",
    )
    .unwrap();
    let out = rvpm(&pkg, &cache, &["test"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .contains("`_helper` is private to its module"),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn copy_works_for_a_class_from_a_git_dependency() {
    let dir = workdir();
    let cache = dir.join("cache");
    seed(
        &cache,
        "github.com/acme/shapes",
        "v1.0.0",
        &[("lib.rv", "class B {\n    y: int\n}\n")],
    );
    std::fs::write(dir.join("rv.toml"), APP).unwrap();
    let out = rvpm(&dir, &cache, &["add", "github.com/acme/shapes@v1.0.0"]);
    assert!(out.status.success(), "{}", text(&out));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/main.rv"),
        "from \"github.com/acme/shapes\" import B\n\nfun main() {\n    let l = [1, 2]\n    let m = l.copy()\n    let b = B(3).copy()\n    print(len(m) + b.y)\n}\n",
    )
    .unwrap();
    let out = rvpm(&dir, &cache, &["run"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains('5'),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn log_file_handler_reports_failed_writes() {
    let dir = workdir();
    std::fs::write(
        dir.join("logfail.rv"),
        "from std.log import Logger, FileHandler\n\nfun main() {\n    let l = Logger.new(\"app\").with_handler(FileHandler(path: \"missing/dir/app.log\"))\n    l.warning(\"kept\")\n    print(\"done\")\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "logfail.rv"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--- Logging error ---\ncannot write to \"missing/dir/app.log\"")
            && stderr.contains("WARN app: kept"),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn raven_check_points_a_package_import_at_rvpm() {
    let dir = workdir();
    let project = dir.join("app");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("rv.toml"), APP).unwrap();
    std::fs::write(
        project.join("src/main.rv"),
        "from \"github.com/acme/db\" import Db, connect\n\nfun main() {\n    let d: Db = connect(text: \"x\")\n    print(d)\n}\n",
    )
    .unwrap();
    let out = raven(&project, &["check", "src/main.rv"]);
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("cannot import `github.com/acme/db`"),
        "{}",
        text(&out)
    );
    assert!(err.contains("rvpm run"), "{}", text(&out));
    assert!(err.contains("rv.toml"), "{}", text(&out));
    assert!(!err.contains("`Db`"), "{}", text(&out));
    assert_eq!(err.matches("error").count(), 1, "{}", text(&out));

    std::fs::write(
        project.join("src/store.rv"),
        "from \"github.com/acme/db\" import connect\n\nfun open() -> int = connect()\n",
    )
    .unwrap();
    std::fs::write(
        project.join("src/main.rv"),
        "from \"./store\" import open\n\nfun main() {\n    print(open())\n}\n",
    )
    .unwrap();
    let out = raven(&project, &["check", "src/main.rv"]);
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("cannot import `github.com/acme/db`"),
        "{}",
        text(&out)
    );
    assert!(err.contains("store.rv"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reading_an_unset_global_panics_with_its_name() {
    let dir = workdir();
    std::fs::write(
        dir.join("early.rv"),
        "fun show() {\n    print(xs[0])\n}\n\nfun make() -> list[int] = [1, 2]\n\nshow()\nlet xs = make()\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "early.rv"]);
    assert_eq!(out.status.code(), Some(101), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("raven panic: `xs` was read before it was set\n  at early.rv:2 in show\n"),
        "{}",
        text(&out)
    );

    std::fs::write(
        dir.join("typed.rv"),
        "var total: int\n\nfun bump() {\n    total += 1\n}\n\nfun main() {\n    bump()\n}\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "typed.rv"]);
    assert_eq!(out.status.code(), Some(101), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`total` was read before it was set"),
        "{}",
        text(&out)
    );

    std::fs::write(
        dir.join("late.rv"),
        "fun show() {\n    print(xs[0], n)\n}\n\nfun make() -> list[int] = [1, 2]\n\nlet xs = make()\nvar n = len(xs)\nn += 1\nshow()\n",
    )
    .unwrap();
    let out = raven(&dir, &["run", "late.rv"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1 3");
    let _ = std::fs::remove_dir_all(&dir);
}
