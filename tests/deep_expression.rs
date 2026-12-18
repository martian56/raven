//! A program with one very long expression compiles and runs. Every pass
//! recurses once per operator in a left-nested chain like `1 + 1 + ...`.

use std::process::Command;

#[test]
fn hundred_thousand_term_sum_builds_and_runs() {
    let terms = 100_000;
    let dir = std::env::temp_dir().join(format!("raven-deep-expr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = format!(
        "fun main() {{\n    let x = {}\n    print(x)\n}}\n",
        vec!["1"; terms].join(" + ")
    );
    std::fs::write(dir.join("sum.rv"), source).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["run", "sum.rv"])
        .current_dir(&dir)
        // Cranelift's optimizer is slow in a debug build and plays no part
        // in this.
        .env("RAVEN_OPT", "none")
        .output()
        .expect("run raven");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "status: {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{terms}\n"));
}

#[test]
fn deeply_nested_parentheses_check() {
    let depth = 20_000;
    let dir = std::env::temp_dir().join(format!("raven-deep-paren-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = format!(
        "fun main() {{\n    let x = {}1{}\n    print(x)\n}}\n",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    std::fs::write(dir.join("deep.rv"), source).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["check", "deep.rv"])
        .current_dir(&dir)
        .output()
        .expect("run raven");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "status: {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}
