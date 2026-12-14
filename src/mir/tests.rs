//! Inline unit tests for the MIR module.
//!
//! Each test runs the full pipeline (lex -> parse -> resolve ->
//! tycheck -> hir -> mir) on a small Raven snippet and asserts
//! structural properties of the resulting program. Wider coverage of
//! the exact textual shape lives in `tests/mir_golden.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::hir::lower_file;
use crate::lexer::Lexer;
use crate::mir::builder::FunctionBuilder;
use crate::mir::ir::{
    MirBlock, MirConstant, MirFunction, MirOperand, MirRvalue, MirStatement, MirTerminator,
};
use crate::mir::ty::MirType;
use crate::mir::{lower_program, MirProgram};
use crate::parser::parse;
use crate::resolve::{resolve_file, LoadedSource, SourceLoader};
use crate::span::Span;
use crate::tycheck::check_file;

struct NoLoader;
impl SourceLoader for NoLoader {
    fn load(&mut self, _i: &Path, _t: &str) -> Option<LoadedSource> {
        None
    }
}

fn dummy_span() -> Span {
    Span::new(Arc::new(PathBuf::from("t.rv")), 0, 0, 1, 1)
}

/// Run the full pipeline on `src` and return the MIR program.
fn compile(src: &str) -> MirProgram {
    let tokens = Lexer::new(src.to_string(), PathBuf::from("t.rv"))
        .tokenize()
        .expect("lex");
    let file = parse(&tokens).expect("parse");
    let mut loader = NoLoader;
    let resolved = resolve_file(&file, &mut loader).expect("resolve");
    let typed = check_file(&resolved).expect("tycheck");
    let hir = lower_file(&typed).expect("hir");
    lower_program(&hir).expect("mir")
}

/// Like `compile`, but merges the bundled prelude first so `print` of a
/// scalar resolves through its `ToString` impl. Tests that print need
/// this, since `print` requires the prelude's `impl ToString for Int`.
fn compile_with_prelude(src: &str) -> MirProgram {
    let tokens = Lexer::new(src.to_string(), PathBuf::from("t.rv"))
        .tokenize()
        .expect("lex");
    let file = parse(&tokens).expect("parse");
    let file = crate::resolve::expand_with_stdlib(&file).expect("stdlib expand");
    let mut loader = NoLoader;
    let resolved = resolve_file(&file, &mut loader).expect("resolve");
    let typed = check_file(&resolved).expect("tycheck");
    let hir = lower_file(&typed).expect("hir");
    lower_program(&hir).expect("mir")
}

#[test]
fn recursive_generic_instantiation_is_rejected_not_hung() {
    // A generic function that instantiates itself at an ever larger type would
    // give the monomorphizer a new key every round and loop forever. It must
    // instead report a clean depth-limit error.
    let src = "class Box[T] { value: T }\nfun deep[T](x: T) {\n    deep(Box(value: x))\n}\nfun main() {\n    deep(0)\n}\n";
    let tokens = Lexer::new(src.to_string(), PathBuf::from("t.rv"))
        .tokenize()
        .expect("lex");
    let file = parse(&tokens).expect("parse");
    let mut loader = NoLoader;
    let resolved = resolve_file(&file, &mut loader).expect("resolve");
    let typed = check_file(&resolved).expect("tycheck");
    let hir = lower_file(&typed).expect("hir");
    let err = lower_program(&hir).expect_err("expected a depth-limit error, not success");
    let msg = format!("{err:?}");
    assert!(msg.contains("nested too deeply"), "got: {msg}");
}

fn find_fn<'a>(p: &'a MirProgram, name: &str) -> &'a MirFunction {
    p.functions
        .iter()
        .find(|f| f.origin == name)
        .unwrap_or_else(|| panic!("function {} not in MIR", name))
}

// ----- Builder smoke tests -----

#[test]
fn empty_program_pretty_prints() {
    let prog = MirProgram::new();
    let rendered = crate::mir::pretty_program(&prog);
    assert!(rendered.contains("(mir"));
}

#[test]
fn builder_emits_single_block_function() {
    let mut b = FunctionBuilder::new("noop".into(), "noop".into(), MirType::Unit, dummy_span());
    let entry = b.new_block();
    b.close_block(
        entry,
        MirTerminator::Return(MirOperand::Const(MirConstant::Unit)),
    );
    let fun = b.finish(entry);
    assert_eq!(fun.blocks.len(), 1);
    assert_eq!(fun.name, "noop");
}

#[test]
fn builder_allocates_distinct_locals() {
    let mut b = FunctionBuilder::new("two".into(), "two".into(), MirType::Int, dummy_span());
    let p = b.add_param("x".into(), MirType::Int);
    let t = b.fresh_temp("tmp", MirType::Int);
    assert_ne!(p.0, t.0);
    assert_eq!(b.locals().len(), 2);
    let entry = b.new_block();
    b.assign(entry, t, MirRvalue::Use(MirOperand::Copy(p)));
    b.close_block(entry, MirTerminator::Return(MirOperand::Copy(t)));
    let fun = b.finish(entry);
    assert_eq!(fun.blocks[0].statements.len(), 1);
}

#[test]
#[should_panic]
fn builder_double_close_panics() {
    let mut b = FunctionBuilder::new("bad".into(), "bad".into(), MirType::Unit, dummy_span());
    let entry = b.new_block();
    b.close_block(
        entry,
        MirTerminator::Return(MirOperand::Const(MirConstant::Unit)),
    );
    b.close_block(
        entry,
        MirTerminator::Return(MirOperand::Const(MirConstant::Unit)),
    );
}

// ----- End to end lowering tests -----

#[test]
fn arithmetic_lowers_to_binop() {
    let prog = compile("fun add(a: int, b: int) -> int { return a + b }");
    let f = find_fn(&prog, "add");
    assert_eq!(f.params.len(), 2);
    let saw_binop = f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::BinaryOp(..),
                ..
            }
        )
    });
    assert!(saw_binop, "expected a binop assignment");
}

#[test]
fn if_branches_become_switch_int() {
    let prog = compile("fun pick(c: bool) -> int { return if c { 1 } else { 2 } }");
    let f = find_fn(&prog, "pick");
    let switches = f
        .blocks
        .iter()
        .filter(|b| matches!(b.terminator, MirTerminator::SwitchInt { .. }))
        .count();
    assert!(switches >= 1, "expected at least one switch-int");
}

#[test]
fn while_loop_has_back_edge() {
    let prog = compile("fun spin() -> () { let i = 0; while i < 10 { } }");
    let f = find_fn(&prog, "spin");
    // The loop's bottom test branches back to the loop header.
    let header = f
        .blocks
        .iter()
        .position(|b| b.is_loop_header)
        .expect("a loop header");
    let back_edge = f.blocks.iter().enumerate().skip(header).any(|(_, b)| {
        b.terminator
            .successors()
            .iter()
            .any(|s| s.0 as usize == header)
    });
    assert!(back_edge, "expected a branch back to the loop header");
}

#[test]
fn return_terminates_block() {
    let prog = compile("fun zero() -> int { return 0 }");
    let f = find_fn(&prog, "zero");
    let returns = f
        .blocks
        .iter()
        .filter(|b| matches!(b.terminator, MirTerminator::Return(_)))
        .count();
    assert!(returns >= 1, "expected a return terminator");
}

#[test]
fn struct_create_emitted_for_struct_literal() {
    let src = r#"
        class Point { x: int, y: int }
        fun mk() -> Point { return Point(x: 1, y: 2) }
    "#;
    let prog = compile(src);
    let f = find_fn(&prog, "mk");
    let saw_struct_create = f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::StructCreate { .. },
                ..
            }
        )
    });
    assert!(saw_struct_create, "expected a struct-create");
}

#[test]
fn option_some_lowers_to_enum_create() {
    // User-written `Some(x)` is recognized as the built in Option
    // constructor and lowers to an `EnumCreate`, so codegen can build the
    // heap value directly rather than calling an undefined `Some` symbol.
    let src = r#"
        fun maybe() -> Option[int] { return Some(42) }
    "#;
    let prog = compile(src);
    let f = find_fn(&prog, "maybe");
    let saw_enum = f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::EnumCreate { variant: 0, .. },
                ..
            }
        )
    });
    assert!(saw_enum, "expected EnumCreate for Some(42)");
}

#[test]
fn try_operator_emits_enum_create_via_some_ctor() {
    let src = r#"
        fun take(o: Option[int]) -> Option[int] {
            let v = o?;
            return Some(v)
        }
    "#;
    let prog = compile(src);
    let f = find_fn(&prog, "take");
    let saw_enum = f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::EnumCreate { .. },
                ..
            }
        )
    });
    assert!(saw_enum, "expected EnumCreate from `?` desugaring");
}

#[test]
fn non_generic_function_kept_as_root() {
    let prog = compile("fun a() -> int { return 1 } fun b() -> int { return 2 }");
    assert!(prog.functions.iter().any(|f| f.origin == "a"));
    assert!(prog.functions.iter().any(|f| f.origin == "b"));
}

#[test]
fn monomorphize_dedupes_repeated_instantiations() {
    // No HIR-level generic call sites are emitted yet, but the
    // worklist seen-set must still treat a repeated insertion of the
    // same root as a no-op. We exercise that by compiling a file with
    // two identical functions and counting outputs.
    let prog = compile("fun a() -> int { return 1 } fun a2() -> int { return 1 }");
    let names: Vec<&str> = prog.functions.iter().map(|f| f.origin.as_str()).collect();
    assert!(names.contains(&"a"));
    assert!(names.contains(&"a2"));
    // No accidental duplicates.
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(names.len(), sorted.len(), "duplicate functions emitted");
}

#[test]
fn mir_type_mangling_is_stable() {
    use crate::mir::ty::MirType;
    assert_eq!(MirType::Int.mangle(), "Int");
    assert_eq!(
        MirType::Option(Box::new(MirType::Int)).mangle(),
        "Option_Int"
    );
    assert_eq!(
        MirType::Result(Box::new(MirType::Int), Box::new(MirType::Str)).mangle(),
        "Result_Int_Str"
    );
}

// ----- Defer lowering -----
//
// A `defer expr` lowers to a thunk closure (a `ClosureCreate`) followed
// by a `__defer_push` call at the point the `defer` statement is reached,
// not at any block exit. The runtime per-frame defer list runs the parked
// thunks in LIFO order at every function return. So lowering is asserted
// structurally here (a push per reached defer, registered in the block
// that reaches it); the LIFO and reached-only run-time behaviour is
// verified end to end by the golden examples and the runtime tests.

/// Count `__defer_push` calls across all of a function's blocks.
fn defer_push_count(f: &MirFunction) -> usize {
    f.blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::Call { callee, .. },
                    ..
                } if callee.mangled == crate::codegen::intrinsics::DEFER_PUSH_FN
            )
        })
        .count()
}

/// True when `block` registers a deferred thunk (`ClosureCreate` then
/// `__defer_push`).
fn block_pushes_defer(block: &MirBlock) -> bool {
    block.statements.iter().any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::Call { callee, .. },
                ..
            } if callee.mangled == crate::codegen::intrinsics::DEFER_PUSH_FN
        )
    })
}

#[test]
fn defer_lowers_to_a_push_per_statement() {
    // Two body-level defers lower to two thunk pushes and mark the
    // function so codegen wires the runtime defer frame.
    let prog = compile_with_prelude(
        r#"
        fun demo() -> int {
            defer print(1)
            defer print(2)
            return 0
        }
    "#,
    );
    let demo = find_fn(&prog, "demo");
    assert!(demo.has_defer, "a function with a defer is marked");
    assert_eq!(
        defer_push_count(demo),
        2,
        "each reached defer pushes one thunk"
    );
}

#[test]
fn nested_block_defer_pushes_inside_the_inner_block() {
    // The defer sits in the `if`'s then-block, so its push lands in a
    // non-entry block (the conditional body), proving reached-only is
    // dynamic: the push only runs when control enters that block, and the
    // thunk runs at the function return rather than the inner block exit.
    let prog = compile_with_prelude(
        r#"
        fun f() -> int {
            print(1)
            if true {
                defer print(2)
                print(3)
            }
            print(4)
            return 0
        }
    "#,
    );
    let f = find_fn(&prog, "f");
    assert!(f.has_defer);
    assert_eq!(defer_push_count(f), 1);

    let entry = &f.blocks[f.entry.0 as usize];
    assert!(
        !block_pushes_defer(entry),
        "the nested defer must not register in the entry block"
    );
    assert!(
        f.blocks
            .iter()
            .filter(|b| b.id != f.entry)
            .any(block_pushes_defer),
        "the nested defer registers in the inner conditional block"
    );
}

#[test]
fn reached_only_defers_register_on_their_branch() {
    // Each branch of the `if` registers its own defer; neither push is in
    // the entry block, so a branch not taken never schedules its thunk.
    let prog = compile_with_prelude(
        r#"
        fun f(taken: bool) -> int {
            if taken {
                defer print(100)
            } else {
                defer print(200)
            }
            return 0
        }
    "#,
    );
    let f = find_fn(&prog, "f");
    assert!(f.has_defer);
    assert_eq!(
        defer_push_count(f),
        2,
        "both branches register their own defer"
    );
    let entry = &f.blocks[f.entry.0 as usize];
    assert!(
        !block_pushes_defer(entry),
        "a conditional defer never registers unconditionally in entry"
    );
}

#[test]
fn function_without_defer_is_not_marked() {
    let prog = compile_with_prelude(
        r#"
        fun plain() -> int {
            return 0
        }
    "#,
    );
    assert!(!find_fn(&prog, "plain").has_defer);
}

// ----- closure capture and invocation -----

/// Find the single `ClosureCreate` rvalue in a function's blocks.
fn closure_create_in(f: &MirFunction) -> &MirRvalue {
    f.blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .find_map(|s| match s {
            MirStatement::Assign {
                rvalue: rv @ MirRvalue::ClosureCreate { .. },
                ..
            } => Some(rv),
            _ => None,
        })
        .expect("expected a ClosureCreate")
}

#[test]
fn capturing_lambda_records_captured_local() {
    // The lambda references the enclosing local `n`, so capture analysis
    // records exactly one capture and emits a ClosureCreate carrying it.
    let prog = compile(
        r#"
        fun make_adder(n: int) -> fun(int) -> int {
            return (x: int) -> int => x + n
        }
    "#,
    );
    let f = find_fn(&prog, "make_adder");
    match closure_create_in(f) {
        MirRvalue::ClosureCreate {
            captures,
            capture_tys,
            ..
        } => {
            assert_eq!(captures.len(), 1, "exactly the captured `n`");
            assert_eq!(capture_tys, &vec![MirType::Int]);
        }
        _ => unreachable!(),
    }
}

#[test]
fn non_capturing_lambda_has_no_captures() {
    // The lambda references only its own parameter, so it captures
    // nothing and the ClosureCreate carries an empty capture list.
    let prog = compile(
        r#"
        fun make() -> fun(int) -> int {
            return (x: int) -> int => x + 1
        }
    "#,
    );
    let f = find_fn(&prog, "make");
    match closure_create_in(f) {
        MirRvalue::ClosureCreate { captures, .. } => {
            assert!(captures.is_empty(), "no enclosing locals referenced");
        }
        _ => unreachable!(),
    }
}

#[test]
fn lambda_body_is_lifted_to_standalone_function() {
    // The lambda body becomes its own MIR function whose leading
    // parameter is the capture environment.
    let prog = compile(
        r#"
        fun make_adder(n: int) -> fun(int) -> int {
            return (x: int) -> int => x + n
        }
    "#,
    );
    let lifted = prog
        .functions
        .iter()
        .find(|f| f.name.contains("$closure$"))
        .expect("a lifted closure body function");
    // env pointer + the lambda's own parameter.
    assert_eq!(lifted.params.len(), 2, "env param plus lambda param");
    let env_decl = lifted.local_decl(lifted.params[0]);
    assert_eq!(env_decl.name, "__env");
    // The body reads the capture from the env.
    let saw_env_load = lifted
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .any(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::EnvLoad { .. },
                    ..
                }
            )
        });
    assert!(saw_env_load, "lifted body reads its captures from the env");
}

#[test]
fn invoking_a_closure_value_emits_closure_call() {
    // Calling a local of function type dispatches indirectly through the
    // Closure object via a ClosureCall rvalue, not a direct Call.
    let prog = compile(
        r#"
        fun apply(f: fun(int) -> int, x: int) -> int {
            return f(x)
        }
    "#,
    );
    let f = find_fn(&prog, "apply");
    let saw_closure_call = f.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| {
        matches!(
            s,
            MirStatement::Assign {
                rvalue: MirRvalue::ClosureCall { .. },
                ..
            }
        )
    });
    assert!(
        saw_closure_call,
        "calling a closure value lowers to ClosureCall"
    );
}

#[test]
fn generic_call_inside_closure_body_is_monomorphized() {
    // Regression for #135: a generic function reachable only through a
    // closure body must still be instantiated. `identity<T>` is called
    // only from the lifted lambda `f`, so its `identity$Int` instance is
    // queued only if the lifted body's pending generic call sites reach
    // the monomorphization worklist. Before the fix those calls were
    // dropped and no instance was emitted, leaving an unresolved callee.
    let prog = compile_with_prelude(
        r#"
        fun identity[T](x: T) -> T = x

        fun apply(f: fun(int) -> int, x: int) -> int {
            return f(x)
        }

        fun main() {
            let f = (x: int) -> int => identity(x) + 1
            print(apply(f, 41))
        }
    "#,
    );
    // The concrete instantiation appears under its mangled symbol.
    assert!(
        prog.functions.iter().any(|f| f.name == "identity$Int"),
        "expected the identity$Int instantiation in the monomorphized program, got {:?}",
        prog.functions
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
    );
    // The lifted closure body that drives the instantiation is present
    // and calls the mangled symbol directly.
    let lifted = prog
        .functions
        .iter()
        .find(|f| f.name.contains("$closure$"))
        .expect("a lifted closure body function");
    let calls_identity_instance = lifted
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .any(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::Call { callee, .. },
                    ..
                } if callee.mangled == "identity$Int"
            )
        });
    assert!(
        calls_identity_instance,
        "the lifted closure body calls the identity$Int instance"
    );
}

#[test]
fn gc_pointer_captures_are_ordered_first() {
    // A closure capturing both a scalar (`k`) and a GC pointer (`s`)
    // places the GC pointer capture first so the runtime's leading
    // `capture_ptr_count` traced-slot contract holds. The lambda is
    // declared with `k` first in source, yet capture ordering puts the
    // String capture ahead of the Int.
    let prog = compile(
        r#"
        fun build(k: int, s: str) -> fun() -> str {
            return () -> str => "${k}${s}"
        }
    "#,
    );
    let f = find_fn(&prog, "build");
    match closure_create_in(f) {
        MirRvalue::ClosureCreate { capture_tys, .. } => {
            assert_eq!(capture_tys.len(), 2);
            assert_eq!(
                capture_tys[0],
                MirType::Str,
                "the GC pointer capture comes first"
            );
            assert_eq!(capture_tys[1], MirType::Int);
        }
        _ => unreachable!(),
    }
}

// ----- Compile-time reflection -----

/// Collect every `String` constant assigned anywhere in a function, in
/// statement order. Reflection builtins lower to such constants.
fn str_constants(f: &MirFunction) -> Vec<String> {
    let mut out = Vec::new();
    for block in &f.blocks {
        for stmt in &block.statements {
            if let MirStatement::Assign { rvalue, .. } = stmt {
                match rvalue {
                    MirRvalue::Use(MirOperand::Const(MirConstant::Str(s))) => out.push(s.clone()),
                    MirRvalue::ArrayLit { elements, .. } => {
                        for e in elements {
                            if let MirOperand::Const(MirConstant::Str(s)) = e {
                                out.push(s.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

#[test]
fn type_name_on_scalar_lowers_to_name_constant() {
    let prog = compile("fun f() -> str = type_name[int]()\n");
    let f = find_fn(&prog, "f");
    assert!(
        str_constants(f).contains(&"int".to_string()),
        "type_name[int]() should lower to the constant \"int\""
    );
}

#[test]
fn type_name_on_struct_lowers_to_name_constant() {
    let prog = compile(
        r#"
        class Point { x: int, y: int }
        fun f() -> str = type_name[Point]()
    "#,
    );
    let f = find_fn(&prog, "f");
    assert!(str_constants(f).contains(&"Point".to_string()));
}

#[test]
fn field_names_on_struct_lowers_to_field_constants() {
    let prog = compile(
        r#"
        class Point { x: int, y: int }
        fun f() -> list[str] = field_names[Point]()
    "#,
    );
    let f = find_fn(&prog, "f");
    let consts = str_constants(f);
    assert_eq!(consts, vec!["x".to_string(), "y".to_string()]);
}

#[test]
fn type_name_on_generic_param_resolves_per_monomorphization() {
    // `describe<T>` is instantiated at two concrete types. Each
    // monomorphization grounds the body's `type_name<T>()` to the concrete
    // name, so the two specialized functions carry different constants.
    let prog = compile(
        r#"
        class Point { x: int, y: int }
        fun describe[T]() -> str = type_name[T]()
        fun main() {
            let a = describe[int]()
            let b = describe[Point]()
        }
    "#,
    );
    let names: Vec<String> = prog
        .functions
        .iter()
        .filter(|f| f.origin == "describe")
        .flat_map(str_constants)
        .collect();
    assert!(
        names.contains(&"int".to_string()),
        "an instantiation should render int, got {:?}",
        names
    );
    assert!(
        names.contains(&"Point".to_string()),
        "the other instantiation should render Point, got {:?}",
        names
    );
}

#[test]
fn top_level_fn_as_cfnptr_lowers_to_fn_addr() {
    // A non-capturing top-level function passed where a `CFnPtr` is
    // expected lowers to a `FnAddr` rvalue naming that function, not the
    // synthetic Unit a plain free name would produce.
    let prog = compile(
        r#"
        extern "C" {
            fun takes_cb(cmp: CFnPtr)
        }
        fun compare(a: CPtr[CInt], b: CPtr[CInt]) -> CInt {
            return __ptr_load[CInt](a) - __ptr_load[CInt](b)
        }
        fun main() {
            takes_cb(compare)
        }
    "#,
    );
    let main = find_fn(&prog, "main");
    let has_fn_addr = main.blocks.iter().any(|b| {
        b.statements.iter().any(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::FnAddr { mangled },
                    ..
                } if mangled == "compare"
            )
        })
    });
    assert!(
        has_fn_addr,
        "main should take the address of `compare` as a CFnPtr"
    );
}

#[test]
fn top_level_fn_as_closure_value_lowers_to_closure_create() {
    // A non-capturing top-level function passed where a Raven closure
    // (`fun(Int) -> Int`) is expected becomes a zero-capture closure
    // object, not a raw function address. The higher-order callee invokes
    // it through the closure calling convention, so a raw `FnAddr` (the
    // C-FFI form) would be dereferenced as a closure and crash. Regression
    // for the named-function-as-closure crash.
    let prog = compile(
        r#"
        fun inc(x: int) -> int = x + 1
        fun apply(f: fun(int) -> int, v: int) -> int = f(v)
        fun main() {
            let r = apply(inc, 41)
        }
    "#,
    );
    let main = find_fn(&prog, "main");
    let has_closure_create = main.blocks.iter().any(|b| {
        b.statements.iter().any(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::ClosureCreate { .. },
                    ..
                }
            )
        })
    });
    assert!(
        has_closure_create,
        "passing `inc` as a closure value should lower to ClosureCreate, got {:?}",
        main.blocks
    );
    let has_fn_addr = main.blocks.iter().any(|b| {
        b.statements.iter().any(|s| {
            matches!(
                s,
                MirStatement::Assign {
                    rvalue: MirRvalue::FnAddr { .. },
                    ..
                }
            )
        })
    });
    assert!(
        !has_fn_addr,
        "a Raven closure value must not lower to a raw FnAddr"
    );
}

#[test]
fn repr_c_struct_layout_is_recorded() {
    // A `@repr(C)` struct of two CInt fields lays out as 8 bytes with the
    // second field at offset 4. The layout is keyed by the struct name and
    // populated only because the struct is repr(C).
    let prog = compile(
        r#"
        @repr(C)
        class Point {
            x: CInt
            y: CInt
        }
        extern "C" {
            fun f(p: Point) -> Point
        }
        fun main() {
            let q = f(Point(x: 1, y: 2))
        }
        "#,
    );
    let layout = prog
        .repr_c_structs
        .get("Point")
        .expect("Point layout recorded");
    assert_eq!(layout.size, 8);
    assert_eq!(layout.fields.len(), 2);
    assert_eq!(layout.fields[0].offset, 0);
    assert_eq!(layout.fields[1].offset, 4);
}

#[test]
fn plain_struct_has_no_repr_c_layout() {
    // A struct without `@repr(C)` is a heap object and gets no by-value
    // FFI layout.
    let prog = compile(
        r#"
        class Point {
            x: int
            y: int
        }
        fun main() {
            let p = Point(x: 1, y: 2)
        }
        "#,
    );
    assert!(prog.repr_c_structs.is_empty());
}

#[test]
fn reflect_metadata_grounds_generic_struct_fields() {
    // A field declared as `T` records the instance's type id, so an Any read
    // back through get_field casts to the concrete type (#1032).
    let prog = compile(
        r#"
        class Box[T] { value: T }
        fun wrap[T](x: T) -> Any = to_any[Box[T]](Box(value: x))
        fun main() {
            let a = to_any[Box[int]](Box(value: 5))
            let b = wrap[str]("x")
        }
        "#,
    );
    let field = |mangle: &str| {
        let info = prog
            .reflect_types
            .get(mangle)
            .unwrap_or_else(|| panic!("no reflect metadata for {mangle}"));
        let f = &info.fields[0];
        (f.type_mangle.clone(), f.is_gc_ptr)
    };
    let int_box = MirType::Int.mangle();
    let str_box = MirType::Str.mangle();
    let box_of = |inner: &str| {
        prog.reflect_types
            .keys()
            .find(|k| k.contains("Box") && k.ends_with(inner))
            .cloned()
            .unwrap_or_else(|| panic!("no Box of {inner}: {:?}", prog.reflect_types.keys()))
    };
    assert_eq!(field(&box_of(&int_box)), (int_box.clone(), false));
    assert_eq!(field(&box_of(&str_box)), (str_box.clone(), true));
    assert!(prog.reflect_types.contains_key(&int_box));
    assert!(prog.reflect_types.contains_key(&str_box));
}

fn has_rvalue(f: &MirFunction, pred: &dyn Fn(&MirRvalue) -> bool) -> bool {
    f.blocks.iter().any(|b| {
        b.statements
            .iter()
            .any(|st| matches!(st, MirStatement::Assign { rvalue, .. } if pred(rvalue)))
    })
}

#[test]
fn inline_lambda_argument_becomes_a_direct_call() {
    let mut prog = compile(
        r#"
        fun apply(f: fun(int) -> int, x: int) -> int = f(x)
        fun main() {
            let base = 7
            var acc = 0
            var i = 0
            while i < 10 {
                acc = acc + apply(x => x * base + 1, i)
                i = i + 1
            }
        }
        "#,
    );
    crate::mir::inline::inline_small_functions(&mut prog);
    let main = find_fn(&prog, "main");
    assert!(
        !has_rvalue(main, &|r| matches!(
            r,
            MirRvalue::ClosureCreate { .. } | MirRvalue::ClosureCall { .. }
        )),
        "the closure should be called directly and not allocated:\n{}",
        crate::mir::pretty::pretty_program(&prog)
    );
}

#[test]
fn escaping_closure_keeps_its_allocation() {
    let mut prog = compile(
        r#"
        class Holder { f: fun(int) -> int }
        fun apply(f: fun(int) -> int, x: int) -> int = f(x)
        fun main() {
            let base = 7
            let f = (x: int) -> int => x + base
            let h = Holder(f: f)
            let a = apply(f, 1)
        }
        "#,
    );
    crate::mir::inline::inline_small_functions(&mut prog);
    let main = find_fn(&prog, "main");
    assert!(has_rvalue(main, &|r| matches!(
        r,
        MirRvalue::ClosureCreate { .. }
    )));
}

#[test]
fn generic_method_resolves_on_its_own_receiver_among_same_named_methods() {
    let prog = compile(
        r#"
        class A[T] { v: T }
        impl[T] A[T] { fun get(self) -> T = self.v }
        class B[T] { v: T }
        impl[T] B[T] { fun get(self) -> T = self.v }
        class C[T] { v: T }
        impl[T] C[T] { fun get(self) -> T = self.v }
        fun main() {
            let b = B(v: true)
            let x = b.get()
            let c = C(v: 1)
            let y = c.get()
        }
        "#,
    );
    let main = find_fn(&prog, "main");
    let callees: Vec<String> = main
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match st {
            MirStatement::Assign {
                rvalue: MirRvalue::Call { callee, .. },
                ..
            } => Some(callee.mangled.clone()),
            _ => None,
        })
        .filter(|n| n.ends_with("$get"))
        .collect();
    assert_eq!(callees, ["B_Bool$get", "C_Int$get"]);
}

#[test]
fn backtrace_names_show_the_type_of_a_method() {
    use crate::mir::lower::display_name;
    assert_eq!(display_name("Option_Int$unwrap", "unwrap"), "Option.unwrap");
    assert_eq!(display_name("My__Type$go", "go"), "My_Type.go");
    assert_eq!(display_name("helper", "util.abc123.helper"), "helper");
}

#[test]
fn statements_carry_their_source_line() {
    let mir = compile("fun main() {\n    let x = 1\n    let y = x + 2\n}\n");
    let main = mir.functions.iter().find(|f| f.origin == "main").unwrap();
    let lines: Vec<u32> = main
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|st| match st {
            MirStatement::Loc(l) => Some(l.line),
            _ => None,
        })
        .collect();
    assert_eq!(lines, vec![1, 2, 3]);
}
