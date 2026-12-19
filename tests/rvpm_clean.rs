//! End-to-end coverage for `rvpm clean`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[test]
fn clean_removes_the_package_target() {
    let root = workdir("package");
    write(
        &root.join("rv.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    write(&root.join("src/main.rv"), "fun main() {}\n");
    write(&root.join("target/raven-out/app"), "binary");
    write(&root.join("target/doc/app.md"), "# app\n");

    let dry = rvpm(&root.join("src"), &["clean", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(stdout(&dry).contains("Would remove"), "{}", stdout(&dry));
    assert!(root.join("target").exists());

    let doc = rvpm(&root, &["clean", "--doc"]);
    assert!(doc.status.success(), "{}", stderr(&doc));
    assert!(!root.join("target/doc").exists());
    assert!(root.join("target/raven-out/app").exists());

    let all = rvpm(&root, &["clean"]);
    assert!(all.status.success(), "{}", stderr(&all));
    assert!(stdout(&all).contains("Removed"), "{}", stdout(&all));
    assert!(!root.join("target").exists());
    assert!(root.join("src/main.rv").exists());

    let again = rvpm(&root, &["clean"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(
        stdout(&again).contains("Nothing to clean"),
        "{}",
        stdout(&again)
    );

    let bad = rvpm(&root, &["clean", "--bogus"]);
    assert!(!bad.status.success());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn clean_workspace_removes_every_member_target() {
    let root = workdir("workspace");
    write(
        &root.join("rv.toml"),
        "[workspace]\nmembers = [\"apps/api\", \"tools/tool\"]\n",
    );
    for (dir, name) in [("apps/api", "api"), ("tools/tool", "tool")] {
        write(
            &root.join(dir).join("rv.toml"),
            &format!("[package]\nname = \"{}\"\nversion = \"0.1.0\"\n", name),
        );
        write(&root.join(dir).join("src/main.rv"), "fun main() {}\n");
        write(&root.join(dir).join("target/raven-out/bin"), "binary");
    }

    let one = rvpm(&root, &["clean", "-p", "tool"]);
    assert!(one.status.success(), "{}", stderr(&one));
    assert!(!root.join("tools/tool/target").exists());
    assert!(root.join("apps/api/target").exists());

    let all = rvpm(&root, &["clean", "--workspace"]);
    assert!(all.status.success(), "{}", stderr(&all));
    assert!(!root.join("apps/api/target").exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn clean_refuses_to_remove_a_member_inside_a_target() {
    let root = workdir("nested");
    write(
        &root.join("rv.toml"),
        "[workspace]\nmembers = [\"app\", \"app/target/inner\"]\n",
    );
    for (dir, name) in [("app", "app"), ("app/target/inner", "inner")] {
        write(
            &root.join(dir).join("rv.toml"),
            &format!("[package]\nname = \"{}\"\nversion = \"0.1.0\"\n", name),
        );
        write(&root.join(dir).join("src/main.rv"), "fun main() {}\n");
    }

    let out = rvpm(&root, &["clean", "--workspace"]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(stderr(&out).contains("lies inside it"), "{}", stderr(&out));
    assert!(root.join("app/target/inner/src/main.rv").exists());

    let one = rvpm(&root, &["clean", "-p", "app"]);
    assert!(!one.status.success(), "{}", stdout(&one));
    assert!(root.join("app/target/inner/src/main.rv").exists());

    let _ = std::fs::remove_dir_all(&root);
}

fn rvpm(current_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rvpm"))
        .args(args)
        .current_dir(current_dir)
        .env("RVPM_CACHE_DIR", current_dir.join(".cache"))
        .env("RVPM_OFFLINE", "1")
        .output()
        .expect("run rvpm")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn workdir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "rvpm-clean-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}
