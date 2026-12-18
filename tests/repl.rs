//! The REPL (`raven` with no arguments) driven through a pipe, and the
//! `raven <file.rv>` shorthand.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn repl(input: &str) -> Output {
    repl_in(&std::env::temp_dir(), input)
}

fn repl_in(dir: &std::path::Path, input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_raven"))
        .current_dir(dir)
        .env(raven::repl::FORCE_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start raven");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write input");
    child.wait_with_output().expect("run raven")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n")
}

fn report(out: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout(out),
        stderr(out)
    )
}

fn workdir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("raven-repl-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("create workdir");
    p
}

#[test]
fn expressions_echo_and_variables_persist() {
    let out = repl("1 + 2\nlet x = 10\nx * 2\nvar xs = [1, 2]\nxs.append(3)\nxs\n\"hi\"\n");
    assert_eq!(
        stdout(&out),
        "3\n20\n[1, 2, 3]\n\"hi\"\n",
        "{}",
        report(&out)
    );
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
}

#[test]
fn definitions_persist_across_multi_line_inputs() {
    let out = repl(
        "fun double(n: int) -> int {\n    return n * 2\n}\nclass Point {\n    x: int\n    y: int\n}\nlet p = Point(x: 1, y: 2)\ndouble(p.x + p.y)\np\nfun double(n: int) -> int {\n    return n * 3\n}\ndouble(1)\n",
    );
    assert_eq!(
        stdout(&out),
        "6\nPoint { x: 1, y: 2 }\n3\n",
        "{}",
        report(&out)
    );
}

#[test]
fn side_effects_run_once() {
    let out = repl("print(\"once\")\nvar n = 0\nn += 1\nn\nn\n");
    assert_eq!(stdout(&out), "once\n1\n1\n", "{}", report(&out));
}

#[test]
fn errors_are_reported_and_the_session_continues() {
    let out = repl("let a = 4\nundefined_name\nlet b: int = \"no\"\na + 1\n");
    let err = stderr(&out);
    assert!(
        err.contains("cannot find `undefined_name`"),
        "{}",
        report(&out)
    );
    assert!(err.contains("<repl>:1:"), "{}", report(&out));
    assert_eq!(stdout(&out), "5\n", "{}", report(&out));
}

#[test]
fn a_panic_does_not_end_the_session() {
    let out = repl("let xs = [1, 2]\nxs[10]\nprint(\"after\")\nxs\n");
    assert!(
        stderr(&out).contains("raven panic: list index out of bounds"),
        "{}",
        report(&out)
    );
    assert_eq!(stdout(&out), "after\n[1, 2]\n", "{}", report(&out));
}

#[test]
fn imports_persist() {
    let out = repl(
        "import std.math\nmath.sqrt(16.0)\nfrom std.json import parse\nlet j = parse(\"[1, 2]\")\nj\nmath.sqrt(9.0)\n",
    );
    assert_eq!(stdout(&out), "4.0\nOk([1,2])\n3.0\n", "{}", report(&out));
}

#[test]
fn an_interrupt_ends_only_the_running_input() {
    let out = repl(
        "extern \"C\" {\n    fun raven_signal_raise()\n}\nvar i = 0\nwhile true {\n    i += 1\n    if i == 1000 {\n        raven_signal_raise()\n    }\n}\ni >= 1000\n",
    );
    assert!(
        stderr(&out).contains("KeyboardInterrupt"),
        "{}",
        report(&out)
    );
    assert_eq!(stdout(&out), "true\n", "{}", report(&out));
}

#[test]
fn exit_ends_the_session() {
    let out = repl("print(1)\nexit()\nprint(2)\n");
    assert_eq!(stdout(&out), "1\n", "{}", report(&out));
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
}

#[test]
fn without_a_terminal_raven_prints_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .env_remove(raven::repl::FORCE_ENV)
        .stdin(Stdio::null())
        .output()
        .expect("run raven");
    assert!(stdout(&out).contains("Usage:"), "{}", report(&out));
    assert_eq!(out.status.code(), Some(0), "{}", report(&out));
}

#[test]
fn a_source_file_runs_without_the_run_command() {
    let dir = workdir("shorthand");
    std::fs::write(
        dir.join("hello.rv"),
        "import std.env\n\nfun main() {\n    print(\"hello ${env.args()[1..]}\")\n}\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .args(["hello.rv", "a", "-b"])
        .current_dir(&dir)
        .output()
        .expect("run raven");
    assert_eq!(stdout(&out), "hello [\"a\", \"-b\"]\n", "{}", report(&out));

    // A missing `.rv` file is still treated as a program to run.
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .arg("missing.rv")
        .current_dir(&dir)
        .output()
        .expect("run raven");
    assert!(stderr(&out).contains("missing.rv"), "{}", report(&out));
    assert!(
        !stderr(&out).contains("unknown subcommand"),
        "{}",
        report(&out)
    );

    // A command name wins over a file of the same name.
    std::fs::write(dir.join("check"), "fun main() {}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .arg("check")
        .current_dir(&dir)
        .output()
        .expect("run raven");
    assert!(
        stderr(&out).contains("check needs a file"),
        "{}",
        report(&out)
    );

    let out = Command::new(env!("CARGO_BIN_EXE_raven"))
        .arg("nosuchcommand")
        .current_dir(&dir)
        .output()
        .expect("run raven");
    assert!(
        stderr(&out).contains("unknown subcommand"),
        "{}",
        report(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_brackets_and_block_strings_continue_the_input() {
    use raven::repl::is_incomplete;
    assert!(is_incomplete("fun f() {"));
    assert!(is_incomplete("let xs = [1,\n2,"));
    assert!(is_incomplete("let s = \"\"\"a"));
    assert!(!is_incomplete("fun f() {\n}"));
    assert!(!is_incomplete("print(\"{\")"));
    assert!(!is_incomplete("1 + 2"));
}

#[test]
fn bindings_a_class_constant_reads_persist() {
    let out = repl(
        "let seed = 5\nclass C {\n    let VALUE: int = seed\n}\nC.VALUE\nseed + C.VALUE\nvar a = 1\nlet b = a + 1\nclass D {\n    let V: int = b\n}\nD.V + b\n",
    );
    assert_eq!(stdout(&out), "5\n10\n4\n", "{}", report(&out));
}

#[test]
fn redefining_a_class_drops_values_of_the_old_one() {
    let out = repl(
        "class P {\n    x: int\n}\nlet old = P(x: 1)\nclass P {\n    x: str\n}\nlet fresh = P(x: \"s\")\nfresh\n",
    );
    assert!(
        stderr(&out).contains("`old` was dropped"),
        "{}",
        report(&out)
    );
    assert_eq!(stdout(&out), "P { x: \"s\" }\n", "{}", report(&out));
}

#[test]
fn a_type_imported_under_another_name_persists() {
    let dir = workdir("alias");
    std::fs::write(dir.join("shapes.rv"), "class Point {\n    x: int\n}\n").unwrap();
    let out = repl_in(
        &dir,
        "from \"./shapes\" import Point as Pt\nlet p = Pt(x: 1)\np.x\nlet ps = [p]\nps\n",
    );
    assert_eq!(stdout(&out), "1\n[Point { x: 1 }]\n", "{}", report(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rebinding_replaces_the_value() {
    let out = repl(
        "let seed = 5\nlet seed = 6\nseed\nlet e = 1\nclass C {\n    let V: int = e\n}\nlet e = 2\nC.V + e\n",
    );
    assert_eq!(stdout(&out), "6\n4\n", "{}", report(&out));
}

#[test]
fn a_panic_in_an_initializer_does_not_end_the_session() {
    let out = repl("let boom = [1][3]\nclass C {\n    let V: int = boom\n}\nprint(\"after\")\n");
    assert!(
        stderr(&out).contains("raven panic: list index out of bounds"),
        "{}",
        report(&out)
    );
    assert!(stdout(&out).ends_with("after\n"), "{}", report(&out));
}

#[test]
fn an_input_with_only_early_bindings_runs_their_initializers() {
    let out = repl(
        "var seed: int = 5; class C {\n    let VALUE: int = seed\n}\nseed\nC.VALUE\nseed = 7\nseed\n",
    );
    assert_eq!(stdout(&out), "5\n5\n7\n", "{}", report(&out));
}

#[test]
fn an_alias_never_captures_a_local_type_of_the_same_name() {
    let dir = workdir("alias-local");
    std::fs::write(dir.join("shapes.rv"), "class Point {\n    x: int\n}\n").unwrap();
    let out = repl_in(
        &dir,
        "from \"./shapes\" import Point as Pt\nclass Point {\n    x: str\n}\nlet p = Pt(x: 1)\nlet q = Point(x: \"s\")\np.x + 1\nq.x\n",
    );
    assert_eq!(stdout(&out), "2\n\"s\"\n", "{}", report(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rebinding_that_panics_keeps_the_old_value() {
    let out = repl("let n = 7\nlet n = [false][3]\nn + 1\n");
    assert_eq!(stdout(&out), "8\n", "{}", report(&out));
}

#[test]
fn an_unknown_c_function_is_an_error() {
    let out = repl("extern \"C\" {\n    fun raven_no_such_function() -> int\n}\nraven_no_such_function()\n1 + 1\n");
    assert!(
        stderr(&out).contains("raven_no_such_function"),
        "{}",
        report(&out)
    );
    assert_eq!(stdout(&out), "2\n", "{}", report(&out));
}

#[test]
fn an_interrupt_reaches_a_catch_panic_the_input_waits_on() {
    let out = repl(
        "from std.sync import catch_panic\nextern \"C\" {\n    fun raven_signal_raise()\n}\nvar r = catch_panic(() => {\n    var i = 0\n    while true {\n        i += 1\n        if i == 1000 {\n            raven_signal_raise()\n        }\n    }\n})\nr\n",
    );
    assert_eq!(
        stdout(&out),
        "Some(\"KeyboardInterrupt\")\n",
        "{}",
        report(&out)
    );
}

#[test]
fn a_value_boxed_as_a_redefined_class_casts_back() {
    let out = repl(
        "class P {\n    x: int\n}\nclass P {\n    x: str\n}; let boxed = to_any[P](P(x: \"s\"))\ncast[P](boxed)\n",
    );
    assert_eq!(stdout(&out), "Some(P { x: \"s\" })\n", "{}", report(&out));
}

#[test]
fn redefining_a_class_drops_values_of_classes_that_hold_it() {
    let out = repl(
        "class P {\n    x: int\n}\nclass Q {\n    p: P\n}\nlet q = Q(p: P(x: 1))\nclass P {\n    x: str\n}\nprint(\"redefined\")\n",
    );
    assert!(stderr(&out).contains("`q` was dropped"), "{}", report(&out));
    assert_eq!(stdout(&out), "redefined\n", "{}", report(&out));
}
