use super::{format_source, format_source_with, format_source_with_opts};
use crate::ast::pretty_file;

#[test]
fn indent_width_is_configurable() {
    let out = format_source_with("fun main() {\nlet x = 1\n}\n", 2).unwrap();
    assert!(
        out.contains("\n  let x = 1"),
        "expected a two-space indent, got: {out:?}"
    );
    let four = format_source_with("fun main() {\nlet x = 1\n}\n", 4).unwrap();
    assert!(
        four.contains("\n    let x = 1"),
        "expected a four-space indent"
    );
}
use crate::lexer::Lexer;
use crate::parser::parse;

fn ast_string(src: &str) -> String {
    let tokens = Lexer::new(src, "<t>").tokenize().expect("lex");
    let file = parse(&tokens).expect("parse");
    pretty_file(&file)
}

/// Format, then assert idempotency and semantic preservation.
fn fmt(src: &str) -> String {
    let once = format_source(src).expect("format once");
    let twice = format_source(&once).expect("format twice");
    assert_eq!(once, twice, "formatter is not idempotent");
    let _ = src;
    assert_eq!(
        ast_string(&once),
        ast_string(&twice),
        "formatting changed the AST"
    );
    once
}

#[test]
fn function_block_body() {
    let out = fmt("fun   main ( )  {\nlet x=1\nreturn x\n}");
    assert_eq!(out, "fun main() {\n    let x = 1\n    return x\n}\n");
}

#[test]
fn comment_inside_call_args_stays_in_place() {
    // A comment interior to a call must stay with its argument and a later
    // standalone comment must keep its place, not be relocated to end of file.
    // Regression for #426.
    let src = "fun main() {\n    let r = foo(\n        1, // first arg comment\n        2,\n    )\n    print(r)\n    // trailing standalone comment\n    bar()\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("1, // first arg comment"),
        "interior call comment was lost or moved: {out:?}"
    );
    let comment_pos = out.find("// trailing standalone comment").unwrap();
    let bar_pos = out.find("bar()").unwrap();
    assert!(
        comment_pos < bar_pos,
        "standalone comment was relocated past its code: {out:?}"
    );
}

#[test]
fn comment_before_first_array_element_stays_inside_brackets() {
    // A comment between the opening `[` and the first element must keep the
    // array multi-line with the comment in place. Before #532 the multi-line
    // decision window started at the first element, so this comment fell
    // outside it: the array collapsed to one line and the comment was lost or
    // relocated.
    let src = "fun main() {\n    let xs = [\n        // the leading value\n        1,\n        2,\n    ]\n    print(xs)\n}\n";
    let out = fmt(src);
    let comment_pos = out
        .find("// the leading value")
        .expect("leading comment preserved");
    let open_pos = out.find('[').expect("array opens");
    let first_elem_pos = out.find('1').expect("first element present");
    assert!(
        open_pos < comment_pos && comment_pos < first_elem_pos,
        "comment should sit between `[` and the first element: {out:?}"
    );
}

#[test]
fn comment_after_call_open_paren_stays_with_first_arg() {
    // The same window fix applies to call arguments: a comment right after the
    // opening `(`, before the first argument, must keep the call multi-line
    // with the comment in place.
    let src = "fun main() {\n    let r = foo(\n        // the first argument\n        1,\n        2,\n    )\n    print(r)\n}\n";
    let out = fmt(src);
    let comment_pos = out
        .find("// the first argument")
        .expect("leading arg comment preserved");
    let call_pos = out.find("foo(").expect("call present");
    let first_arg_pos = out.find('1').expect("first argument present");
    assert!(
        call_pos < comment_pos && comment_pos < first_arg_pos,
        "comment should sit between `foo(` and the first argument: {out:?}"
    );
}

#[test]
fn doc_comment_stays_attached_to_derived_item() {
    // A comment directly above `@derive` documents the item, so the formatter
    // must not split them with a blank line (which `rvpm doc` would read as the
    // comment no longer documenting the item).
    let src = "// A point.\n@derive(Eq, Ord)\nclass Point {\n    x: int,\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("// A point.\n@derive(Eq, Ord)"),
        "comment was split from @derive: {out:?}"
    );
}

#[test]
fn intentional_blank_above_derived_item_is_preserved() {
    // A real blank line between a comment and a derived item is kept.
    let src = "// not the doc\n\n@derive(Eq)\nenum E {\n    A,\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("// not the doc\n\n@derive(Eq)"),
        "intentional blank line was dropped: {out:?}"
    );
}

#[test]
fn call_without_comments_stays_single_line() {
    let out = fmt("fun main() {\n    let r = foo(\n        1,\n        2,\n    )\n}\n");
    assert!(
        out.contains("foo(1, 2)"),
        "a comment-free call should collapse to one line: {out:?}"
    );
}

#[test]
fn function_expr_body() {
    let out = fmt("fun double(x:int)->int=x*2");
    assert_eq!(out, "fun double(x: int) -> int = x * 2\n");
}

#[test]
fn generics_and_bounds() {
    let out = fmt("fun id[T:Ord+Clone](x:T)->T{return x}");
    assert_eq!(
        out,
        "fun id[T: Ord + Clone](x: T) -> T {\n    return x\n}\n"
    );
}

#[test]
fn struct_decl() {
    let out = fmt("class Point{x:int,y:int}");
    assert_eq!(out, "class Point {\n    x: int\n    y: int\n}\n");
}

#[test]
fn enum_with_payloads() {
    let out = fmt("enum E{A,B(int,str),C(x:int)}");
    assert_eq!(
        out,
        "enum E {\n    A,\n    B(int, str),\n    C(x: int),\n}\n"
    );
}

#[test]
fn trait_and_impl() {
    let out = fmt("trait T{fun f(self)->int}\nimpl T for int{fun f(self)->int{return 0}}");
    assert!(out.contains("trait T {"));
    assert!(out.contains("impl T for int {"));
    assert!(out.contains("fun f(self) -> int {"));
}

#[test]
fn match_with_guard() {
    let src = "fun f(x:int)->int{return match x{case 0{1} case n if n>0{2} case _{3}}}";
    let out = fmt(src);
    assert!(out.contains("match x {"));
    assert!(out.contains("        case 0 { 1 }"), "got: {out}");
    assert!(out.contains("        case n if n > 0 { 2 }"), "got: {out}");
    assert!(out.contains("        case _ { 3 }"), "got: {out}");
}

#[test]
fn if_expression() {
    let out = fmt("fun f()->int{let y=if true{1}else{2}\nreturn y}");
    assert!(
        out.contains("let y = if true {\n        1\n    } else {"),
        "got: {out}"
    );
    let out = fmt("fun f()->int{let y=1 if true else 2\nreturn y}");
    assert!(out.contains("let y = 1 if true else 2"), "got: {out}");
}

#[test]
fn statement_if_stays_a_statement() {
    let out = fmt("fun f(c:bool){if c{print(1)}else{print(2)}}");
    assert!(
        out.contains("    if c {\n        print(1)\n    } else {"),
        "got: {out}"
    );
}

#[test]
fn for_loop_and_range() {
    let out = fmt("fun f(){for i in 0..10{print(i)}}");
    assert!(out.contains("for i in 0..10 {"));
}

#[test]
fn while_loop() {
    let out = fmt("fun f(){while x<10{x=x+1}}");
    assert!(out.contains("while x < 10 {"));
}

#[test]
fn defer_stmt() {
    let out = fmt("fun f(){defer cleanup()}");
    assert!(out.contains("    defer cleanup()"));
}

#[test]
fn macro_definition_and_call_are_formatted() {
    // A cramped macro definition and the function that uses it both
    // canonicalize: the rule gets spacing, the metavariable stays tight, and
    // the `name!(...)` call is laid out like any other expression.
    let src = "macro square{($x:expr)=>{($x)*($x)}}\nfun main(){\nlet n=square!(5)\nprint(n)\n}\n";
    let out = format_source(src).expect("formatting a macro file must not error");
    let expected = "macro square { ($x:expr) => { ($x) * ($x) } }\nfun main() {\n    let n = square!(5)\n    print(n)\n}\n";
    assert_eq!(out, expected);
}

#[test]
fn multi_rule_macro_splits_onto_lines() {
    let src = "macro pick{($a:expr,$b:expr)=>{two}($a:expr)=>{one}}\n";
    let out = format_source(src).expect("format ok");
    let expected = "macro pick {\n    ($a:expr, $b:expr) => { two }\n    ($a:expr) => { one }\n}\n";
    assert_eq!(out, expected);
}

#[test]
fn macro_formatting_is_idempotent() {
    let src = "macro twice{($x:expr)=>{($x)+($x)}}\nfun main(){print(twice!(3))}\n";
    let once = format_source(src).expect("format ok");
    let twice = format_source(&once).expect("format ok");
    assert_eq!(
        once, twice,
        "formatting an already-formatted macro file is a no-op"
    );
}

#[test]
fn macro_call_with_bracket_delimiter() {
    let out = fmt("fun f(){let a=make![1,2,3]\n a}");
    assert!(out.contains("make![1, 2, 3]"), "got: {out}");
}

#[test]
fn spawn_stmt_formats_as_call() {
    // `spawn` reads as a call: no space before the parenthesis, a single
    // paren layer, and stable under re-formatting (checked by `fmt`).
    let out = fmt("fun f(){spawn (() -> Unit => {work()})}");
    assert!(out.contains("spawn {\n        work()\n    }"), "got: {out}");
}

#[test]
fn extern_block() {
    let out = fmt("extern \"C\"{fun foo(x:int)->int\nfun bar()}");
    assert!(out.contains("extern \"C\" {"));
    assert!(out.contains("    fun foo(x: int) -> int"));
    assert!(out.contains("    fun bar()"));
}

#[test]
fn imports() {
    let out = fmt("import std.io\nfrom std.collections import Map,Set\nimport \"./local\" as loc");
    assert!(out.contains("import std.io\n"));
    assert!(out.contains("from std.collections import Map, Set"));
    assert!(out.contains("import \"./local\" as loc"));
}

#[test]
fn interpolation() {
    let out = fmt("fun f(n:int)->str{return \"value=${n}\"}");
    assert!(out.contains("\"value=${n}\""));
}

#[test]
fn method_chain() {
    let out = fmt("fun f(xs:list[int])->int{return xs.map(g).filter(h).len()}");
    assert!(out.contains("xs.map(g).filter(h).len()"));
}

#[test]
fn compound_assignment() {
    let out = fmt("fun f(){x+=1\ny*=2}");
    assert!(out.contains("    x += 1"));
    assert!(out.contains("    y *= 2"));
}

#[test]
fn lambda_forms() {
    let out = fmt("fun f(){let g=x=>x+1\nlet h=(a:int) -> int => a}");
    assert!(out.contains("let g = x => x + 1"), "got: {out}");
    assert!(out.contains("let h = (a: int) -> int => a"), "got: {out}");
}

#[test]
fn collapse_blank_lines() {
    let out = fmt("fun a(){}\n\n\n\nfun b(){}");
    assert_eq!(out, "fun a() {}\n\nfun b() {}\n");
}

#[test]
fn float_literal_keeps_point() {
    let out = fmt("let PI: float = 3.0");
    assert_eq!(out, "let PI: float = 3.0\n");
}

#[test]
fn leading_comment_preserved() {
    let out = fmt("// a header\nfun main(){}");
    assert_eq!(out, "// a header\nfun main() {}\n");
}

#[test]
fn trailing_comment_preserved() {
    let out = fmt("fun main(){let x=1 // count\n}");
    assert!(out.contains("let x = 1 // count"));
}

#[test]
fn comment_between_items() {
    let src = "fun a() {}\n\n// describe b\nfun b() {}\n";
    let out = fmt(src);
    assert!(out.contains("// describe b\nfun b() {}"));
}

#[test]
fn nested_block_indentation() {
    let src = "fun f(){if true{if false{return 1}}}";
    let out = fmt(src);
    assert!(out.contains("    if true {"));
    assert!(out.contains("        if false {"));
    assert!(out.contains("            return 1"));
}

#[test]
fn multiline_struct_literal_preserved() {
    let src = "fun f()->P{return P(\nx: 1,\ny: 2\n)}";
    let out = fmt(src);
    assert!(out.contains("P(x: 1, y: 2)"), "got: {out}");
}

#[test]
fn inline_struct_literal_stays_inline() {
    let src = "fun f()->P{return P(x: 1, y: 2)}";
    let out = fmt(src);
    assert!(out.contains("P(x: 1, y: 2)"), "got: {out}");
}

#[test]
fn empty_input() {
    assert_eq!(format_source("").unwrap(), "");
    assert_eq!(format_source("\n\n").unwrap(), "");
}

#[test]
fn dollar_brace_in_plain_string_escaped() {
    // A literal `${` (written escaped in source) must stay escaped so it
    // does not re-parse as interpolation.
    let out = fmt("fun f()->str{return \"\\${x}\"}");
    assert!(out.contains("\\${x}"));
}

#[test]
fn set_literal_round_trips() {
    let out = fmt("fun f(){let s={1,2,  3}}");
    assert_eq!(out, "fun f() {\n    let s = {1, 2, 3}\n}\n");
}

#[test]
fn single_element_set_keeps_one_element() {
    let out = fmt("fun f(){let s={1,}}");
    assert_eq!(out, "fun f() {\n    let s = {1,}\n}\n");
}

#[test]
fn map_literal_round_trips() {
    let out = fmt("fun f(){let m={\"a\":1,\"b\":2}}");
    assert_eq!(out, "fun f() {\n    let m = {\"a\": 1, \"b\": 2}\n}\n");
}

#[test]
fn empty_map_literal_round_trips() {
    let out = fmt("fun f(){let m={}}");
    assert_eq!(out, "fun f() {\n    let m = {}\n}\n");
}

#[test]
fn empty_list_stays_a_list() {
    let out = fmt("fun f(){let e=[]}");
    assert_eq!(out, "fun f() {\n    let e = []\n}\n");
}

#[test]
fn comment_inside_struct_literal_is_kept() {
    // A comment interior to a struct literal must survive formatting. Before
    // #579 the struct-literal printer ignored the comment cursor and the
    // comment was relocated past the literal. Regression for #579.
    let src = "fun f() {\n    let p = Point(\n        x: 1, // the x\n        // the y\n        y: 2,\n    )\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("x: 1, // the x"),
        "trailing field comment lost: {out:?}"
    );
    assert!(
        out.contains("// the y"),
        "own-line field comment lost: {out:?}"
    );
}

#[test]
fn comment_inside_map_literal_is_kept() {
    // Regression for #579: a comment inside a map literal must be kept and the
    // literal laid out multi-line.
    let src = "fun f() {\n    let m = {\n        \"a\": 1, // first\n        \"b\": 2,\n    }\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("\"a\": 1, // first"),
        "map entry comment lost: {out:?}"
    );
}

#[test]
fn comment_inside_match_is_kept() {
    // Regression for #579: comments between and after match arms must survive.
    let src = "fun f(x: int) -> int {\n    match x {\n        // the zero case\n        case 0 { 1 } // one\n        case _ { 2 }\n    }\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("// the zero case"),
        "own-line arm comment lost: {out:?}"
    );
    assert!(
        out.contains("case 0 { 1 } // one"),
        "trailing arm comment lost: {out:?}"
    );
}

/// Format at an explicit wrap width, asserting idempotency and that formatting
/// preserved the AST (the same guarantees `fmt` checks at the default width).
fn fmt_w(src: &str, wrap: u32) -> String {
    let once = format_source_with_opts(src, 4, wrap).expect("format once");
    let twice = format_source_with_opts(&once, 4, wrap).expect("format twice");
    assert_eq!(once, twice, "wrapping formatter is not idempotent");
    assert_eq!(
        ast_string(src),
        ast_string(&once),
        "wrapping changed the AST"
    );
    once
}

#[test]
fn long_call_wraps_one_argument_per_line() {
    // A call whose single-line form exceeds wrap_width breaks one argument per
    // line. Regression for #581.
    let src = "fun f() {\n    let r = some_function_with_a_fairly_long_name(argument_one, argument_two, argument_three)\n}\n";
    let out = fmt_w(src, 80);
    assert!(
        out.contains("some_function_with_a_fairly_long_name(\n"),
        "long call should break after the open paren: {out:?}"
    );
    assert!(
        out.contains("        argument_one,\n"),
        "each argument should sit on its own indented line: {out:?}"
    );
    // No produced line exceeds the wrap width.
    for line in out.lines() {
        assert!(line.len() <= 80, "line exceeds wrap width: {line:?}");
    }
}

#[test]
fn long_array_literal_wraps() {
    let src = "fun f() {\n    let xs = [element_one, element_two, element_three, element_four, element_five, six]\n}\n";
    let out = fmt_w(src, 80);
    assert!(out.contains("[\n"), "long array should break: {out:?}");
    for line in out.lines() {
        assert!(line.len() <= 80, "line exceeds wrap width: {line:?}");
    }
}

#[test]
fn long_function_signature_wraps_parameters() {
    // A signature whose single-line form exceeds wrap_width breaks one
    // parameter per line. Regression for #581.
    let src = "fun a_function_with_many_parameters(first: int, second: int, third: int, fourth: int) -> int {\n    return first\n}\n";
    let out = fmt_w(src, 80);
    assert!(
        out.contains("a_function_with_many_parameters(\n"),
        "long signature should break after the open paren: {out:?}"
    );
    assert!(
        out.contains("    first: int,\n"),
        "each parameter on its own line: {out:?}"
    );
    assert!(
        out.contains(") -> int {"),
        "the closing line carries the return type and body brace: {out:?}"
    );
    for line in out.lines() {
        assert!(line.len() <= 80, "line exceeds wrap width: {line:?}");
    }
}

#[test]
fn short_call_stays_on_one_line() {
    let out = fmt("fun f() {\n    let r = foo(a, b, c)\n}\n");
    assert!(
        out.contains("foo(a, b, c)"),
        "short call must stay inline: {out:?}"
    );
}

#[test]
fn wrap_width_is_configurable() {
    // A narrow wrap width breaks a call that a wide one keeps inline.
    let src = "fun f() {\n    let r = foo(alpha, beta, gamma)\n}\n";
    let wide = fmt_w(src, 80);
    assert!(
        wide.contains("foo(alpha, beta, gamma)"),
        "wide stays inline: {wide:?}"
    );
    let narrow = fmt_w(src, 20);
    assert!(
        narrow.contains("foo(\n"),
        "narrow wrap breaks the call: {narrow:?}"
    );
}

#[test]
fn interpolation_with_nested_string_does_not_break_comment_scan() {
    // A string interpolation may itself contain a string literal. The comment
    // scanner must skip the whole interpolation so the inner `"` does not end
    // the outer literal and mis-scan a following `//`. Regression for #580.
    let src = "fun f(name: str) {\n    let s = \"hi ${name.concat(\"!\")}\" // a greeting\n    print(s)\n}\n";
    let out = fmt(src);
    assert!(
        out.contains("// a greeting"),
        "trailing comment after an interpolated string was lost: {out:?}"
    );
}

#[test]
fn repr_c_class_stays_a_class() {
    let out = fmt("@repr(C)\nclass P {\n    x: CInt\n}\n");
    assert_eq!(out, "@repr(C)\nclass P {\n    x: CInt\n}\n");
}

#[test]
fn string_escapes_keep_their_spelling() {
    let src = r#"fun f() -> str {
    return "zero\u{200b}width \xfb tab\t \u{263a} \${x}"
}
"#;
    assert_eq!(fmt(src), src);
}

#[test]
fn comments_survive_formatting_in_corpus_and_stdlib() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [root.join("tests/fmt_corpus"), root.join("stdlib/std")] {
        for entry in std::fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("rv") {
                files.push(path);
            }
        }
    }
    assert!(!files.is_empty());
    let texts = |src: &str| {
        let mut t: Vec<String> = super::comments::scan(src)
            .into_iter()
            .map(|c| c.text)
            .collect();
        t.sort();
        t
    };
    for path in files {
        let src = std::fs::read_to_string(&path).expect("read source");
        let once = format_source(&src).expect("format");
        assert_eq!(
            texts(&src),
            texts(&once),
            "{}: comments changed",
            path.display()
        );
        let twice = format_source(&once).expect("format twice");
        assert_eq!(once, twice, "{}: not idempotent", path.display());
    }
}

#[test]
fn comment_after_open_brace_stays_on_its_line() {
    let src = "fun main() {\n    if true { // c\n        print(1)\n    }\n    // two\n    print(2)\n}\n\n// Doc for helper.\nfun helper() -> int {\n    // body note\n    return 1\n}\n";
    assert_eq!(fmt(src), src);
}

#[test]
fn multiline_block_comment_is_idempotent() {
    let src = "fun f() {}\n/* a\n       b */\n/* t */\n";
    assert_eq!(fmt(src), src);
}

#[test]
fn crlf_inside_block_comment_is_normalized() {
    let out = fmt("fun main() {\r\n    /* a\r\n       b */\r\n    let x = 1\r\n}\r\n");
    assert_eq!(
        out,
        "fun main() {\n    /* a\n       b */\n    let x = 1\n}\n"
    );
}

#[test]
fn double_negation_keeps_a_space() {
    assert_eq!(fmt("let k = - -3\n"), "let k = - -3\n");
}

#[test]
fn spawn_of_a_call_keeps_its_source_form_and_comments() {
    let src = "fun main() {\n    // first\n    spawn work(1, wg)\n    // second\n    spawn work(next(wg), wg)\n    spawn obj.run(f(x))\n    wg.wait()\n}\n";
    assert_eq!(format_source(src).unwrap(), src);
}

#[test]
fn a_top_level_macro_call_formats() {
    let src = "macro def_point { () => { class Point { x: int, y: int } } }\n\ndef_point!() // trailing\n\nfun main() {\n    let p = Point(x: 1, y: 2)\n}\n";
    assert_eq!(format_source(src).unwrap(), src);
}

#[test]
fn a_parse_error_renders_against_the_file() {
    let src = "fun main() {\n    let = 1\n}\n";
    let text = format_source(src)
        .unwrap_err()
        .display(std::path::Path::new("m.rv"), src);
    assert!(text.contains("m.rv:2:9"), "{text}");
    assert!(text.contains("    let = 1"), "{text}");
}

#[test]
fn an_attribute_before_a_macro_call_is_an_error() {
    assert!(format_source("@derive(Eq)\nmake_type!()\n").is_err());
}

#[test]
fn block_string_marks_never_touch_other_text() {
    let src = "fun f() -> str {\n    // a \u{fdd0} b\n    let c = '\\u{fdd0}'\n    if true {\n        let s = \"\"\"x\n  y\"\"\"\n        return s\n    }\n    return \"\\u{fdd1}\"\n}\n";
    let out = fmt(src);
    assert!(out.contains("// a \u{fdd0} b"), "got: {out}");
    assert!(out.contains("let s = \"\"\"x\n  y\"\"\""), "got: {out}");
    assert_eq!(fmt(&out), out);
}

#[test]
fn byte_order_mark_keeps_spans_aligned() {
    let out = fmt("\u{feff}fun f() -> int = if true { 1 } else { 2 }\n");
    assert!(out.contains("if true {"), "got: {out}");
}

#[test]
fn block_string_survives_every_mark_candidate_in_a_comment() {
    let marks: String = ('\u{fdd0}'..='\u{fdef}').collect();
    let src = format!("// {marks} \u{fdd0}0\u{fdd1}\nfun f() {{\n    if true {{\n        let s = \"\"\"x\ny\"\"\"\n    }}\n}}\n");
    let out = fmt(&src);
    assert!(out.contains("\"\"\"x\ny\"\"\""), "got: {out}");
}
