//! Pattern lowering for `match` arms.
//!
//! Patterns reach MIR as a flat list of arms. The lowering rule
//! depends on the discriminant kind:
//!
//! * For an enum or `Option` / `Result` scrutinee, MIR emits a single
//!   `SwitchEnum` terminator. Each arm block opens with assignments
//!   that bind the variant's payload positions to local names.
//! * For an integer literal scrutinee (and pattern set), MIR emits a
//!   `SwitchInt`. The arms have no payload bindings.
//! * For richer shapes (strings, nested constructors), the lowering
//!   falls back to a chain of `SwitchInt` blocks driven by equality
//!   comparisons. The unit tests pin the basic cases; the wider
//!   feature set is shared with issue #66 (exhaustiveness).

use crate::hir::expr::{HirArm, HirExpr};
use crate::hir::pattern::{HirLiteralPat, HirPattern, HirPatternKind};
use crate::tycheck::Ty;

use super::super::ir::{
    MirBlockId, MirConstant, MirOperand, MirRvalue, MirStatement, MirTerminator,
};
use super::super::ty::MirType;
use super::LowerCx;

/// Lower a HIR match expression. Returns the operand that holds the
/// match's result. `result_ty` is the MIR type of the match value.
pub fn lower_match(
    cx: &mut LowerCx<'_>,
    scrutinee: &HirExpr,
    arms: &[HirArm],
    result_ty: MirType,
) -> MirOperand {
    let scrut_op = super::expr::lower_expr(cx, scrutinee);
    // Apply the monomorphization substitution so a scrutinee whose type
    // mentions a generic parameter (for example `Option<T>` returned by a
    // bound iterator's `next`) yields concrete payload-binding types. Using
    // the raw HIR type would leave `T` abstract, which lowers to a unit
    // slot and produces a type mismatch in the generated code. Strip the
    // `SelfTy(T)` wrapper a method receiver carries so the match dispatches
    // on the underlying enum and projects payloads the same way a plain
    // value scrutinee does.
    let scrut_ty = super::substitute(&scrutinee.ty, cx.subst)
        .strip_self()
        .clone();
    let result_local = cx.builder.fresh_temp("match", result_ty);
    let cont = cx.builder.new_block();

    // A guard needs sequential fall-through, which the switch-based paths
    // cannot express, so any match with a guarded arm takes the sequential
    // lowering regardless of scrutinee type.
    if arms.iter().any(|a| has_nested(&a.pattern)) {
        lower_nested_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
    } else if arms.iter().any(|a| a.guard.is_some()) {
        lower_sequential_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
    } else if is_enum_like(&scrut_ty) {
        lower_enum_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
    } else if matches!(scrut_ty, Ty::Int | Ty::Bool | Ty::Char) {
        // The switch-based int path keys on single values, so a match with a
        // range pattern takes the sequential lowering, which tests bounds.
        if arms
            .iter()
            .any(|a| matches!(a.pattern.kind, HirPatternKind::Range { .. }))
        {
            lower_sequential_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
        } else {
            lower_int_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
        }
    } else {
        lower_fallback_match(cx, scrut_op, &scrut_ty, arms, result_local, cont);
    }

    cx.current = cont;
    cx.diverged = false;
    MirOperand::Copy(result_local)
}

fn is_enum_like(ty: &Ty) -> bool {
    matches!(ty, Ty::Enum { .. } | Ty::Option(_) | Ty::Result(..))
}

fn lower_enum_match(
    cx: &mut LowerCx<'_>,
    scrut: MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    // Allocate one block per arm, then attach the SwitchEnum
    // terminator to the current block.
    let mut targets: Vec<(usize, MirBlockId)> = Vec::new();
    let mut otherwise: Option<MirBlockId> = None;

    // Walk arms once to allocate blocks.
    let mut arm_blocks: Vec<MirBlockId> = Vec::with_capacity(arms.len());
    for _ in arms {
        arm_blocks.push(cx.builder.new_block());
    }

    for (i, arm) in arms.iter().enumerate() {
        match variant_index_of(&arm.pattern, scrut_ty, cx) {
            Some(idx) => targets.push((idx, arm_blocks[i])),
            None => otherwise = Some(arm_blocks[i]),
        }
    }

    cx.builder.close_block(
        cx.current,
        MirTerminator::SwitchEnum {
            discriminant: scrut.clone(),
            targets,
            otherwise,
        },
    );

    for (arm, block) in arms.iter().zip(arm_blocks.iter()) {
        cx.current = *block;
        // The arm's pattern bindings live only for this arm; a fresh scope
        // keeps them from overwriting a same-named variable in the enclosing
        // scope once the match is done.
        cx.push_scope();
        bind_pattern(cx, &arm.pattern, scrut_ty, &scrut);
        let v = super::expr::lower_expr(cx, &arm.body);
        cx.builder.assign(cx.current, result, MirRvalue::Use(v));
        cx.pop_scope();
        if !cx.builder.is_closed(cx.current) {
            cx.builder
                .close_block(cx.current, MirTerminator::Goto(cont));
        }
    }
}

fn lower_int_match(
    cx: &mut LowerCx<'_>,
    scrut: MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    let mut arm_blocks: Vec<MirBlockId> = Vec::with_capacity(arms.len());
    for _ in arms {
        arm_blocks.push(cx.builder.new_block());
    }
    let mut targets: Vec<(i64, MirBlockId)> = Vec::new();
    let mut otherwise: MirBlockId = cont; // fallback to continuation
    for (i, arm) in arms.iter().enumerate() {
        match int_value_of(&arm.pattern) {
            Some(v) => targets.push((v, arm_blocks[i])),
            None => otherwise = arm_blocks[i],
        }
    }

    cx.builder.close_block(
        cx.current,
        MirTerminator::SwitchInt {
            discriminant: scrut.clone(),
            targets,
            otherwise,
        },
    );

    for (arm, block) in arms.iter().zip(arm_blocks.iter()) {
        cx.current = *block;
        cx.push_scope();
        // A binding arm (`other -> ...`) over an int/bool/char scrutinee binds
        // the name to the scrutinee value. Without this the name was unbound in
        // the arm body and read a garbage slot. The scope keeps the binding
        // from leaking past the arm.
        if let HirPatternKind::Binding(name) = &arm.pattern.kind {
            let local = cx
                .builder
                .named_local(name.clone(), super::super::ty::MirType::from_ty(scrut_ty));
            cx.builder
                .assign(*block, local, MirRvalue::Use(scrut.clone()));
            cx.bind(name.clone(), local);
        }
        let v = super::expr::lower_expr(cx, &arm.body);
        cx.builder.assign(cx.current, result, MirRvalue::Use(v));
        cx.pop_scope();
        if !cx.builder.is_closed(cx.current) {
            cx.builder
                .close_block(cx.current, MirTerminator::Goto(cont));
        }
    }
}

fn lower_fallback_match(
    cx: &mut LowerCx<'_>,
    scrut: MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    // Chain of equality checks: for each arm, compare scrut to the
    // pattern literal (when possible) and branch on the result. Bind
    // patterns (the trivial binding case) directly when matched.
    let mut next_test = cx.current;
    let tree = string_dispatch(cx, &scrut, scrut_ty, arms, cont);
    for (i, arm) in arms.iter().enumerate() {
        if let Some(blocks) = &tree {
            lower_fallback_arm(cx, &scrut, scrut_ty, arm, blocks[i], result, cont);
            continue;
        }
        let arm_block = cx.builder.new_block();
        let test_next = cx.builder.new_block();

        match &arm.pattern.kind {
            HirPatternKind::Wildcard | HirPatternKind::Binding(_) => {
                // Always matches; goto arm directly.
                if !cx.builder.is_closed(next_test) {
                    cx.builder
                        .close_block(next_test, MirTerminator::Goto(arm_block));
                }
            }
            HirPatternKind::Literal(lit) => {
                let cmp_local = cx
                    .builder
                    .fresh_temp("cmp", super::super::ty::MirType::Bool);
                // A `String` literal pattern compares by content, not by
                // heap-pointer identity: route it through the string-equality
                // intrinsic. A plain `BinaryOp::Eq` would compare the literal
                // constant's address against the scrutinee's and never match,
                // silently falling through to the wildcard arm.
                let test = if let HirLiteralPat::Str(s) = lit {
                    MirRvalue::Call {
                        callee: super::super::ir::MirFnRef {
                            mangled: super::super::intrinsics::STR_EQ.into(),
                            origin: None,
                        },
                        args: vec![
                            scrut.clone(),
                            MirOperand::Const(MirConstant::Str(s.clone())),
                        ],
                    }
                } else {
                    MirRvalue::BinaryOp(
                        super::super::ir::MirBinOp::Eq,
                        scrut.clone(),
                        MirOperand::Const(literal_to_const(lit)),
                    )
                };
                cx.builder.assign(next_test, cmp_local, test);
                cx.builder.close_block(
                    next_test,
                    MirTerminator::SwitchInt {
                        discriminant: MirOperand::Copy(cmp_local),
                        targets: vec![(0, test_next), (1, arm_block)],
                        otherwise: test_next,
                    },
                );
            }
            _ => {
                // Treat anything else as always-matches for now.
                if !cx.builder.is_closed(next_test) {
                    cx.builder
                        .close_block(next_test, MirTerminator::Goto(arm_block));
                }
            }
        }

        lower_fallback_arm(cx, &scrut, scrut_ty, arm, arm_block, result, cont);
        next_test = test_next;
    }
    // Trailing chain: if no arm matched, fall through to continuation
    // with whatever placeholder the result local already holds.
    if !cx.builder.is_closed(next_test) {
        cx.builder.close_block(next_test, MirTerminator::Goto(cont));
    }
}

/// The body of one arm, entered at `arm_block`.
fn lower_fallback_arm(
    cx: &mut LowerCx<'_>,
    scrut: &MirOperand,
    scrut_ty: &Ty,
    arm: &HirArm,
    arm_block: MirBlockId,
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    cx.current = arm_block;
    cx.push_scope();
    // Bind whatever the pattern introduces: a plain `Binding` name, or the
    // field bindings of a struct destructure. Without this a struct pattern
    // arm reached its body with its fields unbound, so they read as Unit.
    // The scope keeps those bindings from leaking past the arm.
    bind_pattern(cx, &arm.pattern, scrut_ty, scrut);
    let v = super::expr::lower_expr(cx, &arm.body);
    cx.builder.assign(cx.current, result, MirRvalue::Use(v));
    cx.pop_scope();
    if !cx.builder.is_closed(cx.current) {
        cx.builder
            .close_block(cx.current, MirTerminator::Goto(cont));
    }
}

/// Dispatch a match with many string arms by binary search, so it costs a
/// few comparisons instead of one per arm, and compiles in linear time (a
/// chain of thousands of blocks does not). Returns the block of each arm.
fn string_dispatch(
    cx: &mut LowerCx<'_>,
    scrut: &MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    cont: MirBlockId,
) -> Option<Vec<MirBlockId>> {
    const MIN_ARMS: usize = 8;
    if !matches!(scrut_ty, Ty::Str) || arms.len() < MIN_ARMS {
        return None;
    }
    let mut literals: Vec<(&str, usize)> = Vec::with_capacity(arms.len());
    let mut rest = None;
    for (i, arm) in arms.iter().enumerate() {
        match &arm.pattern.kind {
            HirPatternKind::Literal(HirLiteralPat::Str(s)) => literals.push((s, i)),
            HirPatternKind::Wildcard | HirPatternKind::Binding(_) => {
                rest = Some(i);
                break;
            }
            _ => return None,
        }
    }
    literals.sort();
    let blocks: Vec<MirBlockId> = arms.iter().map(|_| cx.builder.new_block()).collect();
    let miss = rest.map_or(cont, |i| blocks[i]);
    let mut work = vec![(cx.current, 0, literals.len())];
    while let Some((at, lo, hi)) = work.pop() {
        if lo == hi {
            cx.builder.close_block(at, MirTerminator::Goto(miss));
            continue;
        }
        let mid = lo + (hi - lo) / 2;
        let (text, arm) = literals[mid];
        let order = cx.builder.fresh_temp("strcmp", MirType::Int);
        cx.builder.assign(
            at,
            order,
            MirRvalue::Call {
                callee: super::super::ir::MirFnRef {
                    mangled: super::super::intrinsics::STR_CMP.into(),
                    origin: None,
                },
                args: vec![
                    scrut.clone(),
                    MirOperand::Const(MirConstant::Str(text.to_string())),
                ],
            },
        );
        let less = cx.builder.new_block();
        let more = cx.builder.new_block();
        cx.builder.close_block(
            at,
            MirTerminator::SwitchInt {
                discriminant: MirOperand::Copy(order),
                targets: vec![(0, blocks[arm]), (-1, less)],
                otherwise: more,
            },
        );
        work.push((less, lo, mid));
        work.push((more, mid + 1, hi));
    }
    Some(blocks)
}

/// Lower a match where at least one arm has a guard. Guards need a sequential
/// fall-through that a `SwitchEnum`/`SwitchInt` cannot express: an arm whose
/// pattern matches but whose guard is false must drop through to the next arm,
/// and two arms may share a pattern with different guards. Each arm is tested in
/// order (a per-arm `SwitchEnum`/`SwitchInt` for a constructor or literal, an
/// unconditional jump for a binding or wildcard); on a match the pattern is
/// bound and the guard, if any, is evaluated, falling through to the next arm
/// when it is false.
fn lower_sequential_match(
    cx: &mut LowerCx<'_>,
    scrut: MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    let mut next_test = cx.current;
    for arm in arms {
        let arm_block = cx.builder.new_block();
        let test_next = cx.builder.new_block();

        match &arm.pattern.kind {
            HirPatternKind::Wildcard | HirPatternKind::Binding(_) => {
                if !cx.builder.is_closed(next_test) {
                    cx.builder
                        .close_block(next_test, MirTerminator::Goto(arm_block));
                }
            }
            HirPatternKind::Literal(lit) => {
                let cmp_local = cx
                    .builder
                    .fresh_temp("cmp", super::super::ty::MirType::Bool);
                let test = if let HirLiteralPat::Str(s) = lit {
                    MirRvalue::Call {
                        callee: super::super::ir::MirFnRef {
                            mangled: super::super::intrinsics::STR_EQ.into(),
                            origin: None,
                        },
                        args: vec![
                            scrut.clone(),
                            MirOperand::Const(MirConstant::Str(s.clone())),
                        ],
                    }
                } else {
                    MirRvalue::BinaryOp(
                        super::super::ir::MirBinOp::Eq,
                        scrut.clone(),
                        MirOperand::Const(literal_to_const(lit)),
                    )
                };
                cx.builder.assign(next_test, cmp_local, test);
                cx.builder.close_block(
                    next_test,
                    MirTerminator::SwitchInt {
                        discriminant: MirOperand::Copy(cmp_local),
                        targets: vec![(1, arm_block)],
                        otherwise: test_next,
                    },
                );
            }
            HirPatternKind::Or(_)
            | HirPatternKind::List { .. }
            | HirPatternKind::Class { .. }
            | HirPatternKind::As { .. } => {
                unreachable!("these patterns take the nested lowering")
            }
            HirPatternKind::Constructor { .. } | HirPatternKind::Struct { .. } => {
                match variant_index_of(&arm.pattern, scrut_ty, cx) {
                    Some(idx) => cx.builder.close_block(
                        next_test,
                        MirTerminator::SwitchEnum {
                            discriminant: scrut.clone(),
                            targets: vec![(idx, arm_block)],
                            otherwise: Some(test_next),
                        },
                    ),
                    None => {
                        if !cx.builder.is_closed(next_test) {
                            cx.builder
                                .close_block(next_test, MirTerminator::Goto(arm_block));
                        }
                    }
                }
            }
            HirPatternKind::Range { lo, hi, inclusive } => {
                // Take the arm only when `lo <= scrut` and `scrut < hi` (or
                // `<= hi` when inclusive). Without this the bounds were ignored
                // and the range arm matched every value.
                let ge_local = cx.builder.fresh_temp("ge", MirType::Bool);
                let hi_local = cx.builder.fresh_temp("lt", MirType::Bool);
                let in_local = cx.builder.fresh_temp("inrange", MirType::Bool);
                cx.builder.assign(
                    next_test,
                    ge_local,
                    MirRvalue::BinaryOp(
                        super::super::ir::MirBinOp::Ge,
                        scrut.clone(),
                        MirOperand::Const(MirConstant::Int(*lo)),
                    ),
                );
                let hi_op = if *inclusive {
                    super::super::ir::MirBinOp::Le
                } else {
                    super::super::ir::MirBinOp::Lt
                };
                cx.builder.assign(
                    next_test,
                    hi_local,
                    MirRvalue::BinaryOp(
                        hi_op,
                        scrut.clone(),
                        MirOperand::Const(MirConstant::Int(*hi)),
                    ),
                );
                cx.builder.assign(
                    next_test,
                    in_local,
                    MirRvalue::BinaryOp(
                        super::super::ir::MirBinOp::And,
                        MirOperand::Copy(ge_local),
                        MirOperand::Copy(hi_local),
                    ),
                );
                cx.builder.close_block(
                    next_test,
                    MirTerminator::SwitchInt {
                        discriminant: MirOperand::Copy(in_local),
                        targets: vec![(1, arm_block)],
                        otherwise: test_next,
                    },
                );
            }
        }

        cx.current = arm_block;
        // The pattern bindings (and the guard that reads them) are scoped to
        // this arm, so a same-named outer variable survives the match.
        cx.push_scope();
        bind_pattern(cx, &arm.pattern, scrut_ty, &scrut);
        // A false guard drops through to the next arm's test.
        if let Some(guard) = &arm.guard {
            let g = super::expr::lower_expr(cx, guard);
            let run = cx.builder.new_block();
            cx.builder.close_block(
                cx.current,
                MirTerminator::SwitchInt {
                    discriminant: g,
                    targets: vec![(1, run)],
                    otherwise: test_next,
                },
            );
            cx.current = run;
        }
        let v = super::expr::lower_expr(cx, &arm.body);
        cx.builder.assign(cx.current, result, MirRvalue::Use(v));
        cx.pop_scope();
        if !cx.builder.is_closed(cx.current) {
            cx.builder
                .close_block(cx.current, MirTerminator::Goto(cont));
        }

        next_test = test_next;
    }
    if !cx.builder.is_closed(next_test) {
        cx.builder.close_block(next_test, MirTerminator::Goto(cont));
    }
}

/// Whether a constructor or struct pattern has a part that is not a plain
/// binding or wildcard.
fn has_nested(pat: &HirPattern) -> bool {
    let simple = |p: &HirPattern| {
        matches!(
            p.kind,
            HirPatternKind::Wildcard | HirPatternKind::Binding(_)
        )
    };
    match &pat.kind {
        HirPatternKind::Constructor { elements, .. } => !elements.iter().all(simple),
        HirPatternKind::Struct { fields, .. } => {
            !fields.iter().filter_map(|f| f.pattern.as_ref()).all(simple)
        }
        HirPatternKind::Or(_)
        | HirPatternKind::List { .. }
        | HirPatternKind::Class { .. }
        | HirPatternKind::As { .. } => true,
        _ => false,
    }
}

/// The names a pattern binds, in first-seen order.
fn bound_names(pat: &HirPattern, out: &mut Vec<String>) {
    match &pat.kind {
        HirPatternKind::Binding(n) => out.push(n.clone()),
        HirPatternKind::Constructor { elements, .. } => {
            for e in elements {
                bound_names(e, out);
            }
        }
        HirPatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(p) => bound_names(p, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        HirPatternKind::Or(alts) => {
            if let Some(a) = alts.first() {
                bound_names(a, out);
            }
        }
        HirPatternKind::Class { pattern, .. } => bound_names(pattern, out),
        HirPatternKind::As { pattern, name } => {
            bound_names(pattern, out);
            out.push(name.clone());
        }
        HirPatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for p in prefix {
                bound_names(p, out);
            }
            if let Some(Some(n)) = rest {
                out.push(n.clone());
            }
            for p in suffix {
                bound_names(p, out);
            }
        }
        HirPatternKind::Wildcard | HirPatternKind::Literal(_) | HirPatternKind::Range { .. } => {}
    }
}

/// Continue only when the trait object `scrut` holds a `class`, and return
/// the value inside it.
fn narrow_to_class(
    cx: &mut LowerCx<'_>,
    class: &Ty,
    targets: &[Ty],
    from_class: bool,
    scrut: &MirOperand,
    fail: MirBlockId,
) -> MirOperand {
    let mty = MirType::from_ty(class);
    let targets: Vec<MirType> = targets.iter().map(MirType::from_ty).collect();
    let test = if from_class {
        MirRvalue::StructIs {
            value: scrut.clone(),
            targets,
        }
    } else {
        MirRvalue::DynIs {
            value: scrut.clone(),
            targets,
        }
    };
    require(cx, test, fail);
    let data = cx.builder.fresh_temp("narrow", mty);
    let value = if from_class {
        MirRvalue::Use(scrut.clone())
    } else {
        MirRvalue::DynData {
            value: scrut.clone(),
        }
    };
    cx.builder.assign(cx.current, data, value);
    MirOperand::Copy(data)
}

/// Test each alternative in turn. The names an alternative binds are copied
/// into locals shared by all alternatives, so the arm body sees one set.
fn test_or_pattern(
    cx: &mut LowerCx<'_>,
    alts: &[HirPattern],
    scrut_ty: &Ty,
    scrut: &MirOperand,
    fail: MirBlockId,
) {
    let mut names = Vec::new();
    if let Some(a) = alts.first() {
        bound_names(a, &mut names);
    }
    let matched = cx.builder.new_block();
    let mut shared: Vec<Option<super::super::ir::MirLocal>> = vec![None; names.len()];
    for (i, alt) in alts.iter().enumerate() {
        let next = if i + 1 == alts.len() {
            fail
        } else {
            cx.builder.new_block()
        };
        cx.push_scope();
        test_pattern(cx, alt, scrut_ty, scrut, next);
        for (slot, name) in shared.iter_mut().zip(names.iter()) {
            let Some(local) = cx.lookup(name) else {
                continue;
            };
            let target = *slot.get_or_insert_with(|| {
                let ty = cx.builder.locals()[local.0 as usize].ty.clone();
                cx.builder.named_local(name.clone(), ty)
            });
            cx.builder
                .assign(cx.current, target, MirRvalue::Use(MirOperand::Copy(local)));
        }
        cx.pop_scope();
        if !cx.builder.is_closed(cx.current) {
            cx.builder
                .close_block(cx.current, MirTerminator::Goto(matched));
        }
        cx.current = next;
    }
    cx.current = matched;
    for (slot, name) in shared.into_iter().zip(names) {
        if let Some(local) = slot {
            cx.bind(name, local);
        }
    }
}

/// Test a list against `[prefix..., *rest, suffix...]`: check the length,
/// then match each fixed element by index and copy out the rest.
fn test_list_pattern(
    cx: &mut LowerCx<'_>,
    pat: (&[HirPattern], &Option<Option<String>>, &[HirPattern]),
    scrut_ty: &Ty,
    scrut: &MirOperand,
    fail: MirBlockId,
) {
    use super::super::ir::{ListMethodOp, MirBinOp};
    let (prefix, rest, suffix) = pat;
    let elem_ty = match scrut_ty {
        Ty::List(t) => (**t).clone(),
        _ => Ty::Error,
    };
    let elem_mty = MirType::from_ty(&elem_ty);
    let fixed = (prefix.len() + suffix.len()) as i64;
    let len = cx.builder.fresh_temp("len", MirType::Int);
    cx.builder.assign(
        cx.current,
        len,
        MirRvalue::ListMethod {
            op: ListMethodOp::Len,
            receiver: scrut.clone(),
            arg: None,
            elem_ty: elem_mty.clone(),
        },
    );
    let op = if rest.is_some() {
        MirBinOp::Ge
    } else {
        MirBinOp::Eq
    };
    require(
        cx,
        MirRvalue::BinaryOp(
            op,
            MirOperand::Copy(len),
            MirOperand::Const(MirConstant::Int(fixed)),
        ),
        fail,
    );
    let element = |cx: &mut LowerCx<'_>, index: MirOperand| {
        let part = cx.builder.fresh_temp("elem", elem_mty.clone());
        cx.builder.assign(
            cx.current,
            part,
            MirRvalue::IndexAccess {
                base: scrut.clone(),
                index,
                checked: false,
            },
        );
        MirOperand::Copy(part)
    };
    for (i, p) in prefix.iter().enumerate() {
        if matches!(p.kind, HirPatternKind::Wildcard) {
            continue;
        }
        let part = element(cx, MirOperand::Const(MirConstant::Int(i as i64)));
        test_pattern(cx, p, &elem_ty, &part, fail);
    }
    for (i, p) in suffix.iter().enumerate() {
        if matches!(p.kind, HirPatternKind::Wildcard) {
            continue;
        }
        let at = cx.builder.fresh_temp("at", MirType::Int);
        cx.builder.assign(
            cx.current,
            at,
            MirRvalue::BinaryOp(
                MirBinOp::Sub,
                MirOperand::Copy(len),
                MirOperand::Const(MirConstant::Int((suffix.len() - i) as i64)),
            ),
        );
        let part = element(cx, MirOperand::Copy(at));
        test_pattern(cx, p, &elem_ty, &part, fail);
    }
    let Some(Some(name)) = rest else {
        return;
    };
    // `*name`: copy elements `prefix.len() .. len - suffix.len()`.
    let list_mty = MirType::from_ty(scrut_ty);
    let out = cx.builder.named_local(name.clone(), list_mty.clone());
    cx.builder.assign(
        cx.current,
        out,
        MirRvalue::ArrayLit {
            ty: list_mty,
            elements: Vec::new(),
        },
    );
    let end = cx.builder.fresh_temp("rest_end", MirType::Int);
    cx.builder.assign(
        cx.current,
        end,
        MirRvalue::BinaryOp(
            MirBinOp::Sub,
            MirOperand::Copy(len),
            MirOperand::Const(MirConstant::Int(suffix.len() as i64)),
        ),
    );
    let i = cx.builder.fresh_temp("rest_i", MirType::Int);
    cx.builder.assign(
        cx.current,
        i,
        MirRvalue::Use(MirOperand::Const(MirConstant::Int(prefix.len() as i64))),
    );
    let header = cx.builder.new_block();
    let body = cx.builder.new_block();
    let exit = cx.builder.new_block();
    cx.builder.mark_loop_header(header);
    cx.builder
        .close_block(cx.current, MirTerminator::Goto(header));
    let more = cx.builder.fresh_temp("rest_more", MirType::Bool);
    cx.builder.assign(
        header,
        more,
        MirRvalue::BinaryOp(MirBinOp::Lt, MirOperand::Copy(i), MirOperand::Copy(end)),
    );
    cx.builder.close_block(
        header,
        MirTerminator::SwitchInt {
            discriminant: MirOperand::Copy(more),
            targets: vec![(1, body)],
            otherwise: exit,
        },
    );
    cx.current = body;
    let item = element(cx, MirOperand::Copy(i));
    let unit = cx.builder.fresh_temp("rest_push", MirType::Unit);
    cx.builder.assign(
        body,
        unit,
        MirRvalue::ListMethod {
            op: ListMethodOp::Push,
            receiver: MirOperand::Copy(out),
            arg: Some(item),
            elem_ty: elem_mty,
        },
    );
    cx.builder.assign(
        body,
        i,
        MirRvalue::BinaryOp(
            MirBinOp::Add,
            MirOperand::Copy(i),
            MirOperand::Const(MirConstant::Int(1)),
        ),
    );
    cx.builder.close_block(body, MirTerminator::Goto(header));
    cx.current = exit;
    cx.bind(name.clone(), out);
}

/// Lower a match whose patterns nest. Each arm tests its whole pattern in
/// order, binding as it goes, and any failed test drops to the next arm.
fn lower_nested_match(
    cx: &mut LowerCx<'_>,
    scrut: MirOperand,
    scrut_ty: &Ty,
    arms: &[HirArm],
    result: super::super::ir::MirLocal,
    cont: MirBlockId,
) {
    for arm in arms {
        let next = cx.builder.new_block();
        cx.push_scope();
        test_pattern(cx, &arm.pattern, scrut_ty, &scrut, next);
        if let Some(guard) = &arm.guard {
            let g = super::expr::lower_expr(cx, guard);
            let run = cx.builder.new_block();
            cx.builder.close_block(
                cx.current,
                MirTerminator::SwitchInt {
                    discriminant: g,
                    targets: vec![(1, run)],
                    otherwise: next,
                },
            );
            cx.current = run;
        }
        let v = super::expr::lower_expr(cx, &arm.body);
        cx.builder.assign(cx.current, result, MirRvalue::Use(v));
        cx.pop_scope();
        if !cx.builder.is_closed(cx.current) {
            cx.builder
                .close_block(cx.current, MirTerminator::Goto(cont));
        }
        cx.current = next;
    }
    if !cx.builder.is_closed(cx.current) {
        cx.builder
            .close_block(cx.current, MirTerminator::Goto(cont));
    }
}

/// Continue in `cx.current` only when `cond` holds; otherwise go to `fail`.
fn require(cx: &mut LowerCx<'_>, cond: MirRvalue, fail: MirBlockId) {
    let flag = cx.builder.fresh_temp("pat", MirType::Bool);
    cx.builder.assign(cx.current, flag, cond);
    let ok = cx.builder.new_block();
    cx.builder.close_block(
        cx.current,
        MirTerminator::SwitchInt {
            discriminant: MirOperand::Copy(flag),
            targets: vec![(1, ok)],
            otherwise: fail,
        },
    );
    cx.current = ok;
}

/// Test `scrut` against `pat`, binding its names. Falls to `fail` on a
/// mismatch and otherwise leaves `cx.current` at the matched path.
fn test_pattern(
    cx: &mut LowerCx<'_>,
    pat: &HirPattern,
    scrut_ty: &Ty,
    scrut: &MirOperand,
    fail: MirBlockId,
) {
    use super::super::ir::MirBinOp;
    match &pat.kind {
        HirPatternKind::Wildcard => {}
        HirPatternKind::Binding(_) => bind_pattern(cx, pat, scrut_ty, scrut),
        HirPatternKind::Or(alts) => test_or_pattern(cx, alts, scrut_ty, scrut, fail),
        HirPatternKind::Class {
            ty,
            pattern,
            targets,
        } => {
            let from_class = matches!(scrut_ty.strip_self(), Ty::Struct { .. });
            let data = narrow_to_class(cx, ty, targets, from_class, scrut, fail);
            test_pattern(cx, pattern, ty, &data, fail);
        }
        HirPatternKind::As { pattern, name } => {
            test_pattern(cx, pattern, scrut_ty, scrut, fail);
            let mut inner = &**pattern;
            while let HirPatternKind::As { pattern, .. } = &inner.kind {
                inner = pattern;
            }
            let (ty, value) = match &inner.kind {
                HirPatternKind::Class { ty, .. } => {
                    let data = cx.builder.fresh_temp("as", MirType::from_ty(ty));
                    let value = if matches!(scrut_ty.strip_self(), Ty::Struct { .. }) {
                        MirRvalue::Use(scrut.clone())
                    } else {
                        MirRvalue::DynData {
                            value: scrut.clone(),
                        }
                    };
                    cx.builder.assign(cx.current, data, value);
                    (ty.clone(), MirOperand::Copy(data))
                }
                _ => (scrut_ty.clone(), scrut.clone()),
            };
            let local = cx.builder.named_local(name.clone(), MirType::from_ty(&ty));
            cx.builder.assign(cx.current, local, MirRvalue::Use(value));
            cx.bind(name.clone(), local);
        }
        HirPatternKind::List {
            prefix,
            rest,
            suffix,
        } => test_list_pattern(cx, (prefix, rest, suffix), scrut_ty, scrut, fail),
        HirPatternKind::Literal(lit) => {
            let test = if let HirLiteralPat::Str(s) = lit {
                MirRvalue::Call {
                    callee: super::super::ir::MirFnRef {
                        mangled: super::super::intrinsics::STR_EQ.into(),
                        origin: None,
                    },
                    args: vec![
                        scrut.clone(),
                        MirOperand::Const(MirConstant::Str(s.clone())),
                    ],
                }
            } else {
                MirRvalue::BinaryOp(
                    MirBinOp::Eq,
                    scrut.clone(),
                    MirOperand::Const(literal_to_const(lit)),
                )
            };
            require(cx, test, fail);
        }
        HirPatternKind::Range { lo, hi, inclusive } => {
            require(
                cx,
                MirRvalue::BinaryOp(
                    MirBinOp::Ge,
                    scrut.clone(),
                    MirOperand::Const(MirConstant::Int(*lo)),
                ),
                fail,
            );
            let op = if *inclusive {
                MirBinOp::Le
            } else {
                MirBinOp::Lt
            };
            require(
                cx,
                MirRvalue::BinaryOp(op, scrut.clone(), MirOperand::Const(MirConstant::Int(*hi))),
                fail,
            );
        }
        HirPatternKind::Constructor { name, elements } => {
            if let Some(idx) = variant_index_of(pat, scrut_ty, cx) {
                let ok = cx.builder.new_block();
                cx.builder.close_block(
                    cx.current,
                    MirTerminator::SwitchEnum {
                        discriminant: scrut.clone(),
                        targets: vec![(idx, ok)],
                        otherwise: Some(fail),
                    },
                );
                cx.current = ok;
            }
            for (i, element) in elements.iter().enumerate() {
                if matches!(element.kind, HirPatternKind::Wildcard) {
                    continue;
                }
                let part_ty = payload_type_at(scrut_ty, name.as_deref(), i, cx);
                let part = cx.builder.fresh_temp("part", MirType::from_ty(&part_ty));
                cx.builder.assign(
                    cx.current,
                    part,
                    MirRvalue::FieldAccess {
                        base: scrut.clone(),
                        // A class keeps its fields from slot 0; an enum
                        // value has its discriminant there.
                        index: if matches!(scrut_ty, Ty::Struct { .. }) {
                            i
                        } else {
                            i + 1
                        },
                    },
                );
                test_pattern(cx, element, &part_ty, &MirOperand::Copy(part), fail);
            }
        }
        HirPatternKind::Struct { name, fields } => {
            let base_slot = match scrut_ty {
                Ty::Struct { .. } => 0,
                _ => {
                    if let Some(idx) = variant_index_of(pat, scrut_ty, cx) {
                        let ok = cx.builder.new_block();
                        cx.builder.close_block(
                            cx.current,
                            MirTerminator::SwitchEnum {
                                discriminant: scrut.clone(),
                                targets: vec![(idx, ok)],
                                otherwise: Some(fail),
                            },
                        );
                        cx.current = ok;
                    }
                    1
                }
            };
            for field in fields {
                let decl_index = field_decl_index(scrut_ty, Some(name), &field.name, cx);
                let part_ty = payload_type_at(scrut_ty, Some(name), decl_index, cx);
                let part = cx.builder.fresh_temp("part", MirType::from_ty(&part_ty));
                cx.builder.assign(
                    cx.current,
                    part,
                    MirRvalue::FieldAccess {
                        base: scrut.clone(),
                        index: decl_index + base_slot,
                    },
                );
                let part_op = MirOperand::Copy(part);
                match &field.pattern {
                    Some(p) => test_pattern(cx, p, &part_ty, &part_op, fail),
                    None => {
                        let local = cx
                            .builder
                            .named_local(field.name.clone(), MirType::from_ty(&part_ty));
                        cx.builder
                            .assign(cx.current, local, MirRvalue::Use(part_op));
                        cx.bind(field.name.clone(), local);
                    }
                }
            }
        }
    }
}

/// Variant index of a constructor pattern against an enum-like type.
/// Returns `None` for wildcard, binding, or unrecognized cases (the
/// caller treats those as the `otherwise` arm).
fn variant_index_of(pat: &HirPattern, scrut_ty: &Ty, cx: &LowerCx<'_>) -> Option<usize> {
    let name = match &pat.kind {
        HirPatternKind::Constructor { name: Some(n), .. } => n,
        HirPatternKind::Struct { name, .. } => name,
        _ => return None,
    };
    match scrut_ty {
        Ty::Option(_) => match name.as_str() {
            "Some" => Some(0),
            "None" => Some(1),
            _ => None,
        },
        Ty::Result(_, _) => match name.as_str() {
            "Ok" => Some(0),
            "Err" => Some(1),
            _ => None,
        },
        Ty::Enum { name: ename, .. } => {
            let decl = cx.decls.enums.get(ename)?;
            decl.variants.iter().position(|v| v.name == *name)
        }
        _ => None,
    }
}

/// Bind the pattern's variables in the current block. For payload
/// positions, emit `EnumCreate`-style projections via field access
/// rvalues with the payload index.
fn bind_pattern(cx: &mut LowerCx<'_>, pat: &HirPattern, scrut_ty: &Ty, scrut: &MirOperand) {
    match &pat.kind {
        HirPatternKind::Wildcard
        | HirPatternKind::Literal(_)
        | HirPatternKind::Range { .. }
        | HirPatternKind::Or(_)
        | HirPatternKind::List { .. }
        | HirPatternKind::Class { .. }
        | HirPatternKind::As { .. } => {}
        HirPatternKind::Binding(name) => {
            let mty = MirType::from_ty(scrut_ty);
            let local = cx.builder.named_local(name.clone(), mty);
            cx.builder
                .assign(cx.current, local, MirRvalue::Use(scrut.clone()));
            cx.bind(name.clone(), local);
        }
        HirPatternKind::Constructor {
            elements,
            name: variant,
        } => {
            // Each element binds the payload at its positional index. The
            // enum value stores its discriminant in slot 0, so payload
            // field `i` lives in slot `i + 1`.
            for (i, element) in elements.iter().enumerate() {
                match &element.kind {
                    HirPatternKind::Binding(name) => {
                        let payload_ty = payload_type_at(scrut_ty, variant.as_deref(), i, cx);
                        let mty = MirType::from_ty(&payload_ty);
                        let local = cx.builder.named_local(name.clone(), mty);
                        cx.builder.assign(
                            cx.current,
                            local,
                            MirRvalue::FieldAccess {
                                base: scrut.clone(),
                                index: i + 1,
                            },
                        );
                        cx.bind(name.clone(), local);
                    }
                    HirPatternKind::Wildcard | HirPatternKind::Literal(_) => {}
                    _ => {
                        // Nested patterns are not implemented yet; the
                        // type checker rejects them today.
                        cx.builder.emit(cx.current, MirStatement::Nop);
                    }
                }
            }
        }
        HirPatternKind::Struct { fields, name } => {
            // A plain struct stores field `i` at slot `i`. A struct-shaped enum
            // variant reserves slot 0 for the discriminant, so its fields start
            // at slot 1. The slot follows the field's declaration order, not the
            // order the pattern lists fields, so `Point { y, x }` still reads the
            // right field.
            let base_slot = match scrut_ty {
                Ty::Struct { .. } => 0,
                _ => 1,
            };
            for field in fields.iter() {
                let decl_index = field_decl_index(scrut_ty, Some(name), &field.name, cx);
                let payload_ty = payload_type_at(scrut_ty, Some(name), decl_index, cx);
                let mty = MirType::from_ty(&payload_ty);
                let access = MirRvalue::FieldAccess {
                    base: scrut.clone(),
                    index: decl_index + base_slot,
                };
                // `{ name: binding }` binds the inner name; shorthand `{ name }`
                // binds the field name itself.
                let bind_name = match &field.pattern {
                    Some(p) => match &p.kind {
                        HirPatternKind::Binding(bname) => Some(bname.clone()),
                        _ => None,
                    },
                    None => Some(field.name.clone()),
                };
                if let Some(bname) = bind_name {
                    let local = cx.builder.named_local(bname.clone(), mty);
                    cx.builder.assign(cx.current, local, access);
                    cx.bind(bname, local);
                }
            }
        }
    }
}

fn payload_type_at(scrut_ty: &Ty, variant: Option<&str>, index: usize, cx: &LowerCx<'_>) -> Ty {
    match scrut_ty {
        // `Some(x)`, `Ok(x)`, and `Err(e)` each bind their single payload at
        // index 0 of their own pattern, so the binding type is selected by the
        // variant, not the positional index. (Selecting by index alone typed
        // `Err(e)` as the `Ok` payload; it only worked while both payloads
        // shared the i64 slot, and produced a bad cast, a Cranelift verifier
        // error, or a segfault once they differed, e.g. `Result<Bool, E>`.)
        Ty::Option(inner) if variant == Some("Some") && index == 0 => (**inner).clone(),
        Ty::Result(t, _) if variant == Some("Ok") && index == 0 => (**t).clone(),
        Ty::Result(_, e) if variant == Some("Err") && index == 0 => (**e).clone(),
        Ty::Enum { name, args, .. } => {
            let Some(vname) = variant else {
                return Ty::Error;
            };
            let Some(decl) = cx.decls.enums.get(name) else {
                return Ty::Error;
            };
            let Some(fty) = decl
                .variants
                .iter()
                .find(|v| v.name == vname)
                .and_then(|v| v.fields.get(index))
                .map(|(_, ty, _)| ty)
            else {
                return Ty::Error;
            };
            let params = super::expr::enum_generic_params(decl);
            if params.is_empty() || args.is_empty() {
                return fty.clone();
            }
            let mut subst = super::SubstMap::new();
            for p in params {
                let Some(arg) = args.get(p.index) else {
                    return Ty::Error;
                };
                subst.insert(p, arg.clone());
            }
            super::substitute(fty, &subst)
        }
        // A plain struct scrutinee: the field type comes from the struct
        // declaration, grounded under the scrutinee's generic arguments.
        Ty::Struct { name, args, .. } => {
            let Some(decl) = cx.decls.structs.get(name) else {
                return Ty::Error;
            };
            let Some((_, fty, _)) = decl.fields.get(index) else {
                return Ty::Error;
            };
            let params = super::expr::struct_generic_params(decl);
            if params.is_empty() || args.is_empty() {
                return fty.clone();
            }
            // Map each parameter to the argument at its own declaration index,
            // not by zip order: a field may mention only a non-leading generic
            // (a struct `Pair<A, B> { second: B }`), and `B` must bind to
            // `args[1]`, not `args[0]`.
            let mut subst = super::SubstMap::new();
            for p in params {
                let Some(arg) = args.get(p.index) else {
                    return Ty::Error;
                };
                subst.insert(p, arg.clone());
            }
            super::substitute(fty, &subst)
        }
        _ => Ty::Error,
    }
}

/// The declaration slot of a named field in a struct or struct-shaped enum
/// variant, so a pattern that lists fields out of order still reads the right
/// one. Falls back to 0 when the field or declaration is unknown.
fn field_decl_index(
    scrut_ty: &Ty,
    variant: Option<&str>,
    field_name: &str,
    cx: &LowerCx<'_>,
) -> usize {
    match scrut_ty {
        Ty::Struct { name, .. } => cx
            .decls
            .structs
            .get(name)
            .and_then(|d| d.fields.iter().position(|(n, _, _)| n == field_name))
            .unwrap_or(0),
        Ty::Enum { name, .. } => {
            let Some(vname) = variant else {
                return 0;
            };
            cx.decls
                .enums
                .get(name)
                .and_then(|d| d.variants.iter().find(|v| v.name == vname))
                .and_then(|v| v.fields.iter().position(|(n, _, _)| n == field_name))
                .unwrap_or(0)
        }
        _ => 0,
    }
}

fn int_value_of(pat: &HirPattern) -> Option<i64> {
    match &pat.kind {
        HirPatternKind::Literal(HirLiteralPat::Int(v)) => Some(*v),
        HirPatternKind::Literal(HirLiteralPat::Bool(b)) => Some(*b as i64),
        HirPatternKind::Literal(HirLiteralPat::Char(c)) => Some(*c as i64),
        _ => None,
    }
}

fn literal_to_const(lit: &HirLiteralPat) -> MirConstant {
    match lit {
        HirLiteralPat::Int(i) => MirConstant::Int(*i),
        HirLiteralPat::Float(v) => MirConstant::Float(*v),
        HirLiteralPat::Bool(b) => MirConstant::Bool(*b),
        HirLiteralPat::Str(s) => MirConstant::Str(s.clone()),
        HirLiteralPat::Char(c) => MirConstant::Char(*c),
    }
}
