//! Two compiles of one program in the same process give the same output.
//! `rvpm test` compiles several suites in one process, and generated names
//! used to carry ids from a process-wide counter.

use std::path::{Path, PathBuf};

fn example(name: &str) -> (String, PathBuf) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name);
    let source = std::fs::read_to_string(&path).expect("read example");
    (source, path)
}

fn mir_text(name: &str) -> String {
    let (source, path) = example(name);
    let mir = raven::driver::lower_to_mir(&source, &path, None)
        .unwrap_or_else(|e| panic!("compile {name}: {e}"));
    raven::mir::pretty_program(&mir)
}

fn object(name: &str) -> Vec<u8> {
    let (source, path) = example(name);
    raven::driver::compile_to_object(&source, &path, None)
        .unwrap_or_else(|e| panic!("compile {name}: {e}"))
}

#[test]
fn compiling_twice_in_one_process_gives_identical_output() {
    // The binaries run the compiler on a big stack too; debug builds recurse
    // deeply.
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(compile_each_twice)
        .unwrap()
        .join()
        .unwrap();
}

fn compile_each_twice() {
    for name in [
        "desugar_names_and_negative_index.rv",
        "closure_capture.rv",
        "derive_json_containers.rv",
    ] {
        assert!(
            mir_text(name) == mir_text(name),
            "{name}: the second compile generated different names"
        );
        assert!(
            object(name) == object(name),
            "{name}: the second compile produced a different object"
        );
    }
}
