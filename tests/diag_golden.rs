//! Golden tests for compiler diagnostics.
//!
//! Every `tests/diag_corpus/*.rv` is run through `raven check` (or
//! `raven fmt` when the file name starts with `fmt_`) and its stderr is
//! diffed against the committed `.rv.err` baseline. Refresh baselines with
//! `RAVEN_UPDATE_DIAG_GOLDEN=1 cargo test --test diag_golden`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("diag_corpus")
}

#[test]
fn diag_golden() {
    let dir = corpus_dir();
    let update = std::env::var("RAVEN_UPDATE_DIAG_GOLDEN").is_ok();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("corpus directory must exist")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rv"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "diagnostics corpus is empty");

    let mut failures = Vec::new();
    for path in entries {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let cmd = if name.starts_with("fmt_") {
            "fmt"
        } else {
            "check"
        };
        let out = Command::new(env!("CARGO_BIN_EXE_raven"))
            .args([cmd, &name])
            .current_dir(&dir)
            .env("NO_COLOR", "1")
            .output()
            .expect("run raven");
        let actual = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
        if out.status.success() {
            failures.push(format!("{name}: expected `raven {cmd}` to fail"));
            continue;
        }
        let golden = dir.join(format!("{name}.err"));
        if update {
            fs::write(&golden, &actual).expect("write baseline");
            continue;
        }
        let expected = fs::read_to_string(&golden)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        if expected != actual {
            failures.push(format!(
                "{name}: diagnostics differ\n--- expected\n{expected}\n--- actual\n{actual}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
