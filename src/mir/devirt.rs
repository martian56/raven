//! Turn a call through a closure whose creation is visible in the same
//! function into a direct call.
//!
//! After inlining `apply(x => x + r, v)`, the caller holds both the
//! `ClosureCreate` and the `ClosureCall` on its result. The call is rewritten
//! to call a copy of the lifted body that takes the captures as leading
//! parameters instead of reading them from the env record, and the closure
//! allocation is dropped when nothing else uses it. The direct copy is then
//! small enough for the next inlining round in the common case.

use std::collections::{HashMap, HashSet};

use super::ir::{
    MirFnRef, MirFunction, MirLocal, MirLocalDecl, MirOperand, MirProgram, MirRvalue, MirStatement,
};
use super::ty::MirType;
use super::visit::{statement_operands, terminator_operands};

pub fn devirtualize_closure_calls(program: &mut MirProgram) -> bool {
    let by_name: HashMap<String, usize> = program
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.clone(), i))
        .collect();
    // Lifted body name to its direct copy, or `None` when it cannot have one.
    let mut direct: HashMap<String, Option<String>> = HashMap::new();
    let mut new_fns: Vec<MirFunction> = Vec::new();
    let mut changed = false;
    for fi in 0..program.functions.len() {
        while let Some(site) = find_site(&program.functions[fi], &direct) {
            if !direct.contains_key(&site.fn_name) {
                let made = by_name
                    .get(&site.fn_name)
                    .and_then(|&i| direct_copy(&program.functions[i]));
                let name = made.as_ref().map(|f| f.name.clone());
                new_fns.extend(made);
                direct.insert(site.fn_name.clone(), name);
            }
            if let Some(Some(name)) = direct.get(&site.fn_name) {
                rewrite(&mut program.functions[fi], &site, name.clone());
                changed = true;
            }
        }
    }
    program.functions.extend(new_fns);
    changed
}

struct Site {
    /// Block and statement of the `ClosureCall`.
    call: (usize, usize),
    /// Block and statement of the `ClosureCreate`.
    create: (usize, usize),
    fn_name: String,
}

struct Defs {
    count: HashMap<MirLocal, usize>,
    site: HashMap<MirLocal, (usize, usize)>,
}

fn defs_of(f: &MirFunction) -> Defs {
    let mut count: HashMap<MirLocal, usize> = HashMap::new();
    let mut site = HashMap::new();
    for p in &f.params {
        *count.entry(*p).or_default() += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (si, st) in b.statements.iter().enumerate() {
            if let MirStatement::Assign { dst, .. } = st {
                *count.entry(*dst).or_default() += 1;
                site.insert(*dst, (bi, si));
            }
        }
    }
    Defs { count, site }
}

fn find_site(f: &MirFunction, direct: &HashMap<String, Option<String>>) -> Option<Site> {
    let defs = defs_of(f);
    for (bi, b) in f.blocks.iter().enumerate() {
        for (si, st) in b.statements.iter().enumerate() {
            let MirStatement::Assign {
                rvalue:
                    MirRvalue::ClosureCall {
                        closure: MirOperand::Copy(c),
                        ..
                    },
                ..
            } = st
            else {
                continue;
            };
            // Walk `c = copy d` links back to the creation. Every link must be
            // the only assignment of its local.
            let mut cur = *c;
            let mut links: Vec<(usize, usize)> = Vec::new();
            let found = loop {
                if defs.count.get(&cur) != Some(&1) || links.len() > f.locals.len() {
                    break None;
                }
                let Some(&(db, ds)) = defs.site.get(&cur) else {
                    break None;
                };
                links.push((db, ds));
                let MirStatement::Assign { rvalue, .. } = &f.blocks[db].statements[ds] else {
                    break None;
                };
                match rvalue {
                    MirRvalue::Use(MirOperand::Copy(d)) => cur = *d,
                    MirRvalue::ClosureCreate { fn_name, .. } => break Some(fn_name.clone()),
                    _ => break None,
                }
            };
            let Some(fn_name) = found else {
                continue;
            };
            if matches!(direct.get(&fn_name), Some(None)) {
                continue;
            }
            let create = *links.last().expect("the chain ends at a creation");
            // The captures are read where the closure is created, so the call
            // must see the closure from the latest run of that creation. That
            // holds when the creation runs at most once, or when it and every
            // copy sit in one block, in order, ahead of the call.
            if in_cycle(f, create.0) {
                let ordered = links
                    .windows(2)
                    .all(|w| w[0].0 == w[1].0 && w[0].1 > w[1].1);
                let (fb, fs) = links[0];
                if !ordered || fb != create.0 || (bi == fb && si <= fs) {
                    continue;
                }
            }
            return Some(Site {
                call: (bi, si),
                create,
                fn_name,
            });
        }
    }
    None
}

/// Whether block `b` can run more than once in one call of `f`.
fn in_cycle(f: &MirFunction, b: usize) -> bool {
    let index: HashMap<_, usize> = f
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id, i))
        .collect();
    let mut seen = vec![false; f.blocks.len()];
    let mut stack: Vec<usize> = Vec::new();
    let push_succ = |i: usize, stack: &mut Vec<usize>| {
        for s in f.blocks[i].terminator.successors() {
            if let Some(&j) = index.get(&s) {
                stack.push(j);
            }
        }
    };
    push_succ(b, &mut stack);
    while let Some(i) = stack.pop() {
        if i == b {
            return true;
        }
        if !std::mem::replace(&mut seen[i], true) {
            push_succ(i, &mut stack);
        }
    }
    false
}

/// A copy of the lifted body `lifted` whose env parameter is replaced by one
/// parameter per capture slot. `None` when the env is used other than by
/// `EnvLoad`.
fn direct_copy(lifted: &MirFunction) -> Option<MirFunction> {
    let env = *lifted.params.first()?;
    let is_env = |op: &MirOperand| matches!(op, MirOperand::Copy(l) if *l == env);
    let mut slots: Vec<Option<MirType>> = Vec::new();
    for b in &lifted.blocks {
        for st in &b.statements {
            match st {
                MirStatement::Assign {
                    dst,
                    rvalue: MirRvalue::EnvLoad { env: e, slot, ty },
                } if is_env(e) && *dst != env => {
                    if slots.len() <= *slot {
                        slots.resize(*slot + 1, None);
                    }
                    slots[*slot] = Some(ty.clone());
                }
                _ => {
                    let mut uses_env =
                        matches!(st, MirStatement::Assign { dst, .. } if *dst == env);
                    statement_operands(st, &mut |op| uses_env |= is_env(op));
                    if uses_env {
                        return None;
                    }
                }
            }
        }
        let mut uses_env = false;
        terminator_operands(&b.terminator, &mut |op| uses_env |= is_env(op));
        if uses_env {
            return None;
        }
    }
    let mut f = lifted.clone();
    f.name = format!("{}$direct", lifted.name);
    let mut params = Vec::with_capacity(slots.len() + lifted.params.len());
    for (i, ty) in slots.into_iter().enumerate() {
        params.push(MirLocal(f.locals.len() as u32));
        f.locals.push(MirLocalDecl {
            name: format!("__cap{}", i),
            ty: ty.unwrap_or(MirType::Int),
            is_param: true,
        });
    }
    f.locals[env.0 as usize].is_param = false;
    for b in &mut f.blocks {
        for st in &mut b.statements {
            if let MirStatement::Assign { rvalue, .. } = st {
                if let MirRvalue::EnvLoad { slot, .. } = rvalue {
                    *rvalue = MirRvalue::Use(MirOperand::Copy(params[*slot]));
                }
            }
        }
    }
    params.extend(lifted.params.iter().skip(1).copied());
    f.params = params;
    Some(f)
}

fn rewrite(f: &mut MirFunction, site: &Site, direct: String) {
    let (cb, cs) = site.create;
    let MirStatement::Assign {
        rvalue:
            MirRvalue::ClosureCreate {
                captures,
                capture_tys,
                ..
            },
        ..
    } = &f.blocks[cb].statements[cs]
    else {
        unreachable!("the site points at a closure creation");
    };
    let captures = captures.clone();
    let capture_tys = capture_tys.clone();

    // At the call, each capture must still hold the value it had at the
    // creation. A constant, a parameter never assigned, or a local assigned
    // once earlier in the creation's block does; anything else is first copied
    // into a fresh local right before the creation.
    let defs = defs_of(f);
    let stable = |op: &MirOperand| match op {
        MirOperand::Copy(l) => {
            defs.count.get(l) == Some(&1)
                && match defs.site.get(l) {
                    None => f.params.contains(l),
                    Some(&(b, s)) => b == cb && s < cs,
                }
        }
        _ => true,
    };
    let mut caps = Vec::with_capacity(captures.len());
    let mut copies = Vec::new();
    let mut fresh = Vec::new();
    for (op, ty) in captures.iter().zip(&capture_tys) {
        if stable(op) {
            caps.push(op.clone());
        } else {
            let t = MirLocal((f.locals.len() + fresh.len()) as u32);
            fresh.push(MirLocalDecl {
                name: "__cap".to_string(),
                ty: ty.clone(),
                is_param: false,
            });
            copies.push(MirStatement::Assign {
                dst: t,
                rvalue: MirRvalue::Use(op.clone()),
            });
            caps.push(MirOperand::Copy(t));
        }
    }
    f.locals.extend(fresh);
    let shift = copies.len();
    if shift > 0 {
        if let MirStatement::Assign {
            rvalue: MirRvalue::ClosureCreate { captures, .. },
            ..
        } = &mut f.blocks[cb].statements[cs]
        {
            captures.clone_from(&caps);
        }
        f.blocks[cb].statements.splice(cs..cs, copies);
    }
    let (kb, mut ks) = site.call;
    if kb == cb && ks >= cs {
        ks += shift;
    }
    let st = &mut f.blocks[kb].statements[ks];
    let MirStatement::Assign {
        dst,
        rvalue: MirRvalue::ClosureCall { args, .. },
    } = st
    else {
        unreachable!("the site points at a closure call");
    };
    caps.extend(args.iter().cloned());
    *st = MirStatement::Assign {
        dst: *dst,
        rvalue: MirRvalue::Call {
            callee: MirFnRef {
                mangled: direct,
                origin: None,
            },
            args: caps,
        },
    };
    remove_dead_closures(f);
}

/// Drop closure creations, and copies of closure values, whose result nothing
/// reads.
fn remove_dead_closures(f: &mut MirFunction) {
    loop {
        let mut used: HashSet<MirLocal> = HashSet::new();
        let mut note = |op: &MirOperand| {
            if let MirOperand::Copy(l) = op {
                used.insert(*l);
            }
        };
        for b in &f.blocks {
            for st in &b.statements {
                statement_operands(st, &mut note);
            }
            terminator_operands(&b.terminator, &mut note);
        }
        let locals = &f.locals;
        let mut removed = false;
        for b in &mut f.blocks {
            b.statements.retain(|st| {
                let dead = match st {
                    MirStatement::Assign { dst, rvalue } if !used.contains(dst) => match rvalue {
                        MirRvalue::ClosureCreate { .. } => true,
                        MirRvalue::Use(MirOperand::Copy(_)) => {
                            matches!(locals[dst.0 as usize].ty, MirType::Function { .. })
                        }
                        _ => false,
                    },
                    _ => false,
                };
                removed |= dead;
                !dead
            });
        }
        if !removed {
            return;
        }
    }
}
