//! `rvpm search`, name lookup in `rvpm add`, and `rvpm doc --html`.

use std::path::PathBuf;
use std::process::Command;

use raven::pkg::index::{find_by_name, load_index, parse_index, search, BUNDLED_INDEX};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "rvpm-search-doc-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rvpm(dir: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rvpm"))
        .args(args)
        .current_dir(dir)
        .env_remove("RVPM_INDEX")
        .output()
        .expect("run rvpm")
}

#[test]
fn the_bundled_index_is_valid_and_listed_in_the_docs() {
    let index = parse_index(BUNDLED_INDEX).unwrap();
    assert!(index.len() >= 10);
    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/guide/libraries.md"),
    )
    .unwrap();
    let mut names = std::collections::HashSet::new();
    for e in &index {
        assert!(names.insert(e.name.to_lowercase()), "duplicate {}", e.name);
        let gh = raven::resolve::GithubPath::parse(&e.path).expect("a github path");
        assert!(gh.subpath.is_empty(), "{}", e.path);
        assert!(!e.description.is_empty());
        assert!(
            page.contains(&format!("| `{}` | `{}` |", e.name, e.path)),
            "docs/guide/libraries.md has no row for {}",
            e.name
        );
    }
}

#[test]
fn search_ranks_names_above_tags_and_descriptions() {
    let index = load_index().unwrap();
    let hits = search(&index, "postgres");
    assert_eq!(hits[0].name, "raven-postgres");
    assert!(hits.iter().any(|e| e.name == "nest-orm"));
    assert!(search(&index, "terminal ui")
        .iter()
        .any(|e| e.name == "plumage"));
    assert!(search(&index, "no-such-thing-at-all").is_empty());
    assert_eq!(search(&index, "").len(), index.len());

    assert_eq!(
        find_by_name(&index, "postgres").unwrap().name,
        "raven-postgres"
    );
    assert_eq!(find_by_name(&index, "NEST-ORM").unwrap().name, "nest-orm");
    assert!(find_by_name(&index, "requests").is_none());
}

#[test]
fn rvpm_search_prints_matches() {
    let dir = temp_dir("search");
    let out = rvpm(&dir, &["search", "sqlite"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("raven-sqlite"), "{stdout}");
    assert!(
        stdout.contains("github.com/martian56/raven-sqlite"),
        "{stdout}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn rvpm_add_with_an_unknown_name_suggests_packages() {
    let dir = temp_dir("add");
    assert!(rvpm(&dir, &["init", "app"]).status.success());
    let out = rvpm(&dir, &["add", "plumag"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no package named `plumag`"), "{stderr}");
    assert!(stderr.contains("github.com/martian56/plumage"), "{stderr}");
    let manifest = std::fs::read_to_string(dir.join("rv.toml")).unwrap();
    assert!(!manifest.contains("plumage"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn rvpm_new_scaffolds_a_test() {
    let dir = temp_dir("new");
    assert!(rvpm(&dir, &["new", "app"]).status.success());
    let test = std::fs::read_to_string(dir.join("app/src/main_test.rv")).unwrap();
    assert!(test.contains("fun test_greeting()"));
    assert!(rvpm(&dir, &["new", "--lib", "lib"]).status.success());
    let test = std::fs::read_to_string(dir.join("lib/lib_test.rv")).unwrap();
    assert!(test.contains("from \"./lib\" import greet"));
    std::fs::remove_dir_all(&dir).ok();
}

const LIB: &str = r#"// Shapes and their areas.

// A 2D point.
class Point {
    x: float
    y: float = 0.0

    // Distance from the origin, rounded to `digits`.
    fun norm(self, digits: int = 2) -> float {
        return (self.x * self.x + self.y * self.y).sqrt()
    }

    fun _hidden(self) {}
}

// Picks one.
//
// - `a` when `flag` is true
// - `b` otherwise
fun pick(a: int, b: int, flag: bool = true) -> int {
    if flag {
        return a
    }
    return b
}

enum Shape {
    Circle(r: float)
    Square(side: float)
}
"#;

#[test]
fn doc_writes_markdown_and_an_html_site() {
    let dir = temp_dir("doc");
    std::fs::write(
        dir.join("rv.toml"),
        "[package]\nname = \"shapes\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib.rv"), LIB).unwrap();

    let out = rvpm(&dir, &["doc"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = std::fs::read_to_string(dir.join("target/doc/shapes.md")).unwrap();
    assert!(
        md.contains("fun pick(a: int, b: int, flag: bool = true) -> int"),
        "{md}"
    );
    assert!(md.contains("#### Point.norm"), "{md}");
    assert!(
        md.contains("fun norm(self, digits: int = 2) -> float"),
        "{md}"
    );
    assert!(!md.contains("_hidden"), "{md}");
    assert!(
        md.contains("class Point {\n    x: float\n    y: float = 0.0\n}"),
        "{md}"
    );

    let out = rvpm(&dir, &["doc", "--html"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let site = dir.join("target/doc/shapes");
    let index = std::fs::read_to_string(site.join("index.html")).unwrap();
    assert!(index.contains("<a href=\"lib.html\">lib.rv</a>"), "{index}");
    assert!(index.contains("Shapes and their areas."), "{index}");
    let page = std::fs::read_to_string(site.join("lib.html")).unwrap();
    assert!(page.contains("id=\"Point.norm\""), "{page}");
    assert!(page.contains("rounded to <code>digits</code>"), "{page}");
    assert!(
        page.contains("<li><code>a</code> when <code>flag</code> is true</li>"),
        "{page}"
    );
    assert!(page.contains("Circle(r: float)"), "{page}");
    assert!(site.join("style.css").is_file());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn doc_std_writes_the_standard_library() {
    let dir = temp_dir("std");
    let report = raven::doc::generate_std(&dir).unwrap();
    assert!(report.item_count > 100);
    let index = std::fs::read_to_string(dir.join("index.html")).unwrap();
    assert!(index.contains("std.json"));
    let json = std::fs::read_to_string(dir.join("std.json.html")).unwrap();
    assert!(json.contains("id=\"parse\""), "std.json documents parse");
    std::fs::remove_dir_all(&dir).ok();
}
