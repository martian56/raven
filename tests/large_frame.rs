//! A function whose stack frame spans many pages runs. Without stack probes
//! its prologue jumps past the guard page and the first touch faults.

use std::process::Command;

#[test]
fn function_with_thousands_of_locals_runs() {
    let n = 2500;
    let dir = std::env::temp_dir().join(format!("raven-large-frame-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let body: String = (0..n)
        .map(|i| format!("    let v{i} = n + \"{i}\"\n"))
        .collect();
    let source = format!(
        "fun big(n: str) -> str {{\n{body}    return v{}\n}}\n\nfun main() {{\n    print(big(\"a\"))\n}}\n",
        n - 1
    );
    std::fs::write(dir.join("big.rv"), source).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["run", "big.rv"])
        .current_dir(&dir)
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
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("a{}\n", n - 1)
    );
}
