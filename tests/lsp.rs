//! Drives `raven lsp` with JSON-RPC messages: through `Server::handle` for
//! the language features, and through the real binary for the stdio framing.

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use raven::lsp::text::{path_to_uri, read_message, uri_to_path, write_message, LineIndex};
use raven::lsp::Server;
use serde_json::{json, Value};

/// Analysis recurses on the program, like the compiler, which runs on a
/// thread with a large stack.
fn with_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

struct Client {
    server: Server,
    next_id: i64,
    notes: Vec<Value>,
}

impl Client {
    fn new() -> Client {
        let mut c = Client {
            server: Server::new(),
            next_id: 0,
            notes: Vec::new(),
        };
        let init = c.request("initialize", json!({ "capabilities": {} }));
        assert!(init["capabilities"]["hoverProvider"].as_bool().unwrap());
        c.notify("initialized", json!({}));
        c
    }

    fn notify(&mut self, method: &str, params: Value) {
        let out = self
            .server
            .handle(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        self.notes.extend(out);
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let out = self
            .server
            .handle(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut result = None;
        for m in out {
            if m["id"] == json!(id) {
                assert!(m.get("error").is_none(), "{m}");
                result = Some(m["result"].clone());
            } else {
                self.notes.push(m);
            }
        }
        result.expect("a response")
    }

    fn open(&mut self, name: &str, text: &str) -> String {
        let uri = path_to_uri(&doc_path(name));
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "languageId": "raven", "version": 1, "text": text } }),
        );
        let out = self.server.flush();
        self.notes.extend(out);
        uri
    }

    fn diagnostics(&self, uri: &str) -> Vec<Value> {
        self.notes
            .iter()
            .rev()
            .find(|n| n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == uri)
            .map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
            .expect("published diagnostics")
    }

    fn at(&mut self, method: &str, uri: &str, text: &str, needle: &str, nth: usize) -> Value {
        let (line, character) = position_of(text, needle, nth);
        self.request(
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "context": { "includeDeclaration": true },
            }),
        )
    }
}

fn doc_path(name: &str) -> PathBuf {
    std::env::temp_dir().join("raven-lsp-tests").join(name)
}

/// The position of the `nth` occurrence of `needle`, counted from zero.
fn position_of(text: &str, needle: &str, nth: usize) -> (u32, u32) {
    let off = text
        .match_indices(needle)
        .nth(nth)
        .unwrap_or_else(|| panic!("`{needle}` #{nth} in the text"))
        .0;
    LineIndex::new(text).position(text, off)
}

fn labels(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn positions_count_utf16_units() {
    let text = "a\nh\u{e9}llo \u{1f600}x\n";
    let ix = LineIndex::new(text);
    let x = text.find('x').unwrap();
    assert_eq!(ix.position(text, x), (1, 8));
    assert_eq!(ix.offset(text, 1, 8), x);
    assert_eq!(ix.offset(text, 1, 99), text.len() - 1);
    assert_eq!(ix.offset(text, 9, 0), text.len());
}

#[test]
fn file_uris_round_trip() {
    assert_eq!(
        uri_to_path("file:///c%3A/Users/me/my%20app/main.rv").unwrap(),
        PathBuf::from("c:/Users/me/my app/main.rv")
    );
    assert_eq!(
        uri_to_path("file:///home/me/a.rv").unwrap(),
        PathBuf::from("/home/me/a.rv")
    );
    assert_eq!(
        path_to_uri(Path::new("/home/me/my app.rv")),
        "file:///home/me/my%20app.rv"
    );
    assert!(uri_to_path("untitled:Untitled-1").is_none());
}

#[test]
fn reports_type_errors_and_clears_them_after_a_fix() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "fun main() {\n    let x: int = \"text\"\n    print(x)\n}\n";
        let uri = c.open("type_error.rv", text);
        let diags = c.diagnostics(&uri);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["severity"], 1);
        assert_eq!(diags[0]["range"]["start"]["line"], 1);

        c.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{
                    "range": {
                        "start": { "line": 1, "character": 17 },
                        "end": { "line": 1, "character": 23 },
                    },
                    "text": "5",
                }],
            }),
        );
        assert!(c.server.pending());
        let out = c.server.flush();
        c.notes.extend(out);
        assert!(c.diagnostics(&uri).is_empty(), "{:?}", c.diagnostics(&uri));
    });
}

#[test]
fn a_syntax_error_leaves_the_other_functions_working() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "fun broken() {\n    let = \n}\n\nfun helper(n: int) -> int {\n    return n * 2\n}\n\nfun main() {\n    let total = helper(21)\n    print(total)\n}\n";
        let uri = c.open("syntax_error.rv", text);
        let diags = c.diagnostics(&uri);
        assert!(!diags.is_empty());
        assert_eq!(diags[0]["range"]["start"]["line"], 1, "{diags:?}");

        let hover = c.at("textDocument/hover", &uri, text, "total", 1);
        let value = hover["contents"]["value"].as_str().unwrap();
        assert!(value.contains("total: int"), "{value}");

        let def = c.at("textDocument/definition", &uri, text, "helper", 1);
        assert_eq!(def["uri"], uri);
        let (line, ch) = position_of(text, "helper", 0);
        assert_eq!(
            def["range"]["start"],
            json!({ "line": line, "character": ch })
        );
    });
}

#[test]
fn hover_shows_signatures_and_doc_comments() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "// Doubles a number.\nfun double(n: int) -> int {\n    return n * 2\n}\n\nfun main() {\n    print(double(4))\n}\n";
        let uri = c.open("hover.rv", text);
        let hover = c.at("textDocument/hover", &uri, text, "double", 1);
        let value = hover["contents"]["value"].as_str().unwrap();
        assert!(value.contains("fun double(n: int) -> int"), "{value}");
        assert!(value.contains("Doubles a number."), "{value}");
    });
}

#[test]
fn completes_members_after_a_dot() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "class Point {\n    x: int\n    y: int\n\n    fun norm(self) -> int {\n        return self.x + self.y\n    }\n}\n\nfun main() {\n    let p = Point(x: 1, y: 2)\n    p.\n}\n";
        let uri = c.open("members.rv", text);
        let (line, character) = position_of(text, "p.\n", 0);
        let items = c.request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character + 2 },
            }),
        );
        let names = labels(&items);
        for want in ["x", "y", "norm"] {
            assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
        }

        let s = "fun main() {\n    let s = \"abc\"\n    print(s.up)\n}\n";
        let uri = c.open("str_members.rv", s);
        let (line, character) = position_of(s, "up)", 0);
        let items = c.request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character + 2 },
            }),
        );
        assert!(labels(&items).iter().any(|n| n == "upper"));
    });
}

#[test]
fn completes_stdlib_modules_and_their_names() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "import std.\n";
        let uri = c.open("imports.rv", text);
        let items = c.request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 11 } }),
        );
        let names = labels(&items);
        assert!(names.iter().any(|n| n == "math"), "{names:?}");
        assert!(names.iter().any(|n| n == "json"), "{names:?}");

        let text = "from std.math import \n";
        let uri = c.open("from_import.rv", text);
        let items = c.request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 21 } }),
        );
        assert!(labels(&items).iter().any(|n| n == "sqrt"));
    });
}

#[test]
fn goes_to_a_stdlib_definition() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "from std.math import sqrt\n\nfun main() {\n    print(sqrt(2.0))\n}\n";
        let uri = c.open("stdlib_def.rv", text);
        let def = c.at("textDocument/definition", &uri, text, "sqrt", 1);
        let target = uri_to_path(def["uri"].as_str().unwrap()).unwrap();
        assert!(target.ends_with("std/math.rv"), "{def}");
        let src = std::fs::read_to_string(&target).unwrap();
        let line = def["range"]["start"]["line"].as_u64().unwrap() as usize;
        assert!(src.lines().nth(line).unwrap().contains("sqrt"), "{def}");
    });
}

#[test]
fn finds_references_in_the_document() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "fun main() {\n    var n = 1\n    n = n + 1\n    print(n)\n}\n";
        let uri = c.open("refs.rv", text);
        let refs = c.at("textDocument/references", &uri, text, "n)", 0);
        assert!(refs.as_array().unwrap().len() >= 3, "{refs}");
    });
}

/// The text at each range of a references reply, as `line:word`.
fn found(text: &str, refs: &Value) -> Vec<String> {
    let mut out: Vec<String> = refs
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let at = |k: &str| {
                let p = &r["range"][k];
                let line = p["line"].as_u64().unwrap() as usize;
                (line, p["character"].as_u64().unwrap() as usize)
            };
            let ((line, s), (_, e)) = (at("start"), at("end"));
            format!("{}:{}", line + 1, &text.lines().nth(line).unwrap()[s..e])
        })
        .collect();
    out.sort();
    out
}

const SHAPES: &str = "class Point {
    x: int

    fun norm(self) -> int = self.x
}

fun helper(p: Point, scale: int = 1) -> int {
    return p.norm() * scale
}

fun main() {
    let n = helper(Point(x: 2), scale: 3)
    print(\"${n}\", n, helper(Point(1)))
}
";

#[test]
fn finds_references_from_declarations_and_items() {
    with_stack(|| {
        let mut c = Client::new();
        let uri = c.open("refs_items.rv", SHAPES);
        let mut refs = |needle: &str, nth: usize| {
            found(
                SHAPES,
                &c.at("textDocument/references", &uri, SHAPES, needle, nth),
            )
        };
        assert_eq!(refs("n = helper", 0), ["12:n", "13:n", "13:n"]);
        assert_eq!(refs("norm", 0), ["4:norm", "8:norm"]);
        assert_eq!(refs("norm", 1), ["4:norm", "8:norm"]);
        assert_eq!(refs("helper", 0), ["12:helper", "13:helper", "7:helper"]);
        assert_eq!(
            refs("Point", 1),
            ["12:Point", "13:Point", "1:Point", "7:Point"]
        );
        assert_eq!(refs("x: int", 0), ["12:x", "2:x", "4:x"]);
        assert_eq!(refs("scale", 0), ["12:scale", "7:scale", "8:scale"]);
    });
}

#[test]
fn renames_a_symbol_or_says_why_not() {
    with_stack(|| {
        let mut c = Client::new();
        let uri = c.open("rename.rv", SHAPES);
        let mut rename = |needle: &str, new: &str| {
            let (line, character) = position_of(SHAPES, needle, 0);
            let out = c.server.handle(json!({
                "jsonrpc": "2.0", "id": 99, "method": "textDocument/rename",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character },
                    "newName": new,
                },
            }));
            out.into_iter().find(|m| m["id"] == 99).unwrap()
        };
        let edits = rename("scale", "factor");
        assert_eq!(
            edits["result"]["changes"][&uri].as_array().unwrap().len(),
            3
        );
        assert_eq!(rename("scale", "1x")["error"]["code"], -32803);
        assert_eq!(rename("scale", "class")["error"]["code"], -32803);
        assert_eq!(rename("print", "show")["error"]["code"], -32803);
        assert_eq!(rename("helper", "Point")["error"]["code"], -32803);

        let shadow = "fun main() {\n    let x = 1\n    let y = 2\n    print(x, y)\n}\n";
        let uri = c.open("rename_shadow.rv", shadow);
        for (line, new) in [(1, "y"), (2, "x")] {
            let out = c.server.handle(json!({
                "jsonrpc": "2.0", "id": 98, "method": "textDocument/rename",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": 8 },
                    "newName": new,
                },
            }));
            let reply = out.into_iter().find(|m| m["id"] == 98).unwrap();
            assert_eq!(reply["error"]["code"], -32803, "{reply}");
        }
    });
}

#[test]
fn shows_the_signature_of_the_call_being_written() {
    with_stack(|| {
        let mut c = Client::new();
        let mut help = |call: &str| {
            let text = SHAPES.replace(
                "    print(\"${n}\", n, helper(Point(1)))\n",
                &format!("    {call}\n"),
            );
            let uri = c.open("signature.rv", &text);
            let (line, _) = position_of(&text, &format!("    {call}"), 0);
            let r = c.request(
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": 4 + call.len() },
                }),
            );
            (
                r["signatures"][0]["label"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                r["activeParameter"].as_u64().unwrap_or(99),
            )
        };
        let helper = "helper(p: Point, scale: int = 1) -> int".to_string();
        assert_eq!(help("helper("), (helper.clone(), 0));
        assert_eq!(help("helper(Point(1), "), (helper.clone(), 1));
        assert_eq!(help("helper(scale: "), (helper, 1));
        assert_eq!(help("helper(Point("), ("Point(x: int)".into(), 0));
        assert_eq!(help("\"abc\".replace(\"a\", ").1, 1);
        assert_eq!(help("(1, ").0, "");
    });
}

#[test]
fn an_open_quote_keeps_the_rest_of_the_file() {
    with_stack(|| {
        let mut c = Client::new();
        for bad in ["print(\"abc", "# a comment", "let h\u{e9}llo = 1"] {
            let text = SHAPES.replace(
                "    let n = helper(Point(x: 2), scale: 3)",
                &format!("    {bad}"),
            );
            let uri = c.open("open_quote.rv", &text);
            assert!(!c.diagnostics(&uri).is_empty());
            let hover = c.at("textDocument/hover", &uri, &text, "norm", 1);
            let value = hover["contents"]["value"]
                .as_str()
                .unwrap_or("")
                .to_string();
            assert!(value.contains("fun norm(self) -> int"), "{bad}: {hover}");
            let syms = c.request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri } }),
            );
            assert_eq!(
                labels_of(&syms, "name"),
                ["Point", "helper", "main"],
                "{bad}"
            );
        }
    });
}

#[test]
fn completion_leaves_out_internals() {
    with_stack(|| {
        let mut c = Client::new();
        for value in ["{\"a\": 1}", "{1, 2}", "[1]", "\"s\""] {
            let text = format!("fun main() {{\n    let d = {value}\n    d.\n}}\n");
            let uri = c.open("internals.rv", &text);
            let (line, character) = position_of(&text, "d.\n", 0);
            let items = c.request(
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line, "character": character + 2 },
                }),
            );
            let names = labels(&items);
            assert!(names.iter().any(|n| n == "len"), "{value}: {names:?}");
            for no in [
                "slots",
                "used",
                "vals",
                "hashes",
                "new",
                "with_capacity",
                "add_",
                "le",
                "index",
                "set_index",
                "equals",
            ] {
                assert!(!names.iter().any(|n| n == no), "{value}: {no} in {names:?}");
            }
        }
    });
}

#[test]
fn lists_document_symbols() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "let LIMIT = 3\n\nclass Point {\n    x: int\n\n    fun show(self) -> str {\n        return \"p\"\n    }\n}\n\nenum Color {\n    Red\n    Green\n}\n\nfun main() {\n}\n";
        let uri = c.open("symbols.rv", text);
        let syms = c.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        );
        let names = labels_of(&syms, "name");
        assert_eq!(names, ["LIMIT", "Point", "Color", "main"]);
        let point = &syms[1];
        assert_eq!(labels_of(&point["children"], "name"), ["x", "show"]);
        assert_eq!(labels_of(&syms[2]["children"], "name"), ["Red", "Green"]);
    });
}

fn labels_of(v: &Value, key: &str) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s[key].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn formats_the_document() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "fun main(){\nprint(1)\n}\n";
        let uri = c.open("fmt.rv", text);
        let edits = c.request(
            "textDocument/formatting",
            json!({ "textDocument": { "uri": uri }, "options": { "tabSize": 4, "insertSpaces": true } }),
        );
        let new_text = edits[0]["newText"].as_str().unwrap();
        assert_eq!(new_text, "fun main() {\n    print(1)\n}\n");
    });
}

#[test]
fn unknown_requests_get_method_not_found() {
    let mut server = Server::new();
    let out = server.handle(json!({ "jsonrpc": "2.0", "id": 7, "method": "workspace/nothing" }));
    assert_eq!(out[0]["error"]["code"], -32601);
}

#[test]
fn serves_over_stdio_until_exit() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_raven"))
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start raven lsp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let send = |w: &mut std::process::ChildStdin, v: Value| write_message(w, &v).unwrap();

    send(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} } }),
    );
    let init = read_message(&mut stdout).unwrap().unwrap();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "raven");

    let uri = path_to_uri(&doc_path("stdio.rv"));
    send(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
            "textDocument": { "uri": uri, "languageId": "raven", "version": 1,
                "text": "fun main() {\n    let x: int = true\n}\n" } } }),
    );
    let diags = read_message(&mut stdout).unwrap().unwrap();
    assert_eq!(diags["method"], "textDocument/publishDiagnostics");
    assert_eq!(diags["params"]["diagnostics"].as_array().unwrap().len(), 1);

    send(
        &mut stdin,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" }),
    );
    let reply = read_message(&mut stdout).unwrap().unwrap();
    assert_eq!(reply["id"], 2);
    send(&mut stdin, json!({ "jsonrpc": "2.0", "method": "exit" }));
    stdin.flush().ok();
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn methods_and_module_members_resolve() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "import std.math\n\nclass Box {\n    n: int\n\n    // The value inside.\n    fun get(self) -> int {\n        return self.n\n    }\n}\n\nfun main() {\n    let b = Box(n: 3)\n    print(b.get())\n    print(math.sqrt(2.0))\n}\n";
        let uri = c.open("methods.rv", text);
        let hover = c.at("textDocument/hover", &uri, text, "get()", 0);
        let value = hover["contents"]["value"].as_str().unwrap();
        assert!(value.contains("fun get(self) -> int"), "{value}");
        assert!(value.contains("The value inside."), "{value}");

        let def = c.at("textDocument/definition", &uri, text, "get()", 0);
        let (line, ch) = position_of(text, "get", 0);
        assert_eq!(
            def["range"]["start"],
            json!({ "line": line, "character": ch })
        );

        let def = c.at("textDocument/definition", &uri, text, "sqrt", 0);
        assert!(
            def["uri"].as_str().unwrap().ends_with("std/math.rv"),
            "{def}"
        );

        let text = "import std.math\n\nfun main() {\n    math.\n}\n";
        let uri = c.open("module_members.rv", text);
        let (line, character) = position_of(text, "math.\n", 0);
        let items = c.request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character + 5 },
            }),
        );
        assert!(labels(&items).iter().any(|n| n == "sqrt"));
    });
}

#[test]
fn a_class_after_a_broken_item_still_parses() {
    with_stack(|| {
        let mut c = Client::new();
        let text = "const X = 1\n\nclass Point {\n    x: int\n}\n";
        let uri = c.open("recover_class.rv", text);
        assert!(!c.diagnostics(&uri).is_empty());
        let syms = c.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        );
        assert_eq!(labels_of(&syms, "name"), ["Point"]);
    });
}
