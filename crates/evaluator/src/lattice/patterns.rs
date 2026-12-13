//! Conservative equality of lazy pattern values when deduplicating choices.
//! Comparing the key alone would equate e.g. `[string]: int` with
//! `[string]: string`. Instantiating the template here would be premature
//! because a key alias only gets its value when a concrete field matches.
use rscue_hir::{HirArena, HirExpr, HirExprId, ResolvedRef};
use smallvec::SmallVec;

use crate::eval_ops::walk_env_depth;
use crate::graph::{ConjunctSource, EnvId, EvalArena, EvalState, PatternEntry, Vertex};

pub(super) fn same_template(
    a: &PatternEntry,
    b: &PatternEntry,
    arena: &EvalArena,
    hir: Option<&HirArena>,
) -> bool {
    if a.close_mode != b.close_mode {
        return false;
    }
    if a.template_expr == b.template_expr && a.env == b.env {
        return true;
    }
    let alias_scope =
        |p: &PatternEntry| u16::from(p.key_alias.is_some() || p.value_alias.is_some());
    same_expression(
        (a.template_expr, a.env, alias_scope(a)),
        (b.template_expr, b.env, alias_scope(b)),
        arena,
        hir,
    )
}

/// Compare simple deferred fields without evaluating optional constraints.
/// For compound or partially evaluated inputs we retain both branches.
pub(super) fn same_deferred_field(
    a: &Vertex,
    b: &Vertex,
    arena: &EvalArena,
    hir: Option<&HirArena>,
) -> bool {
    if a.state != EvalState::Unstarted || b.state != EvalState::Unstarted {
        return false;
    }
    let ([l], [r]) = (a.conjuncts.as_slice(), b.conjuncts.as_slice()) else {
        return false;
    };
    let (ConjunctSource::Expr(le), ConjunctSource::Expr(re)) = (&l.source, &r.source) else {
        return false;
    };
    if l.close_mode != r.close_mode
        && !hir.is_some_and(|hir| {
            matches!(
                hir.expr(*le),
                HirExpr::Ref {
                    reference: ResolvedRef::Universe(_),
                    ..
                } | HirExpr::Bottom(_)
            )
        })
    {
        return false;
    }
    // Both literal owners are being compared field by field. References
    // to the same sibling name agree if the two owners agree.
    if let Some(hir) = hir
        && let (HirExpr::Ref { reference: x, .. }, HirExpr::Ref { reference: y, .. }) =
            (hir.expr(*le), hir.expr(*re))
        && matches!(x, ResolvedRef::Field { depth: 0, .. })
        && x == y
        && arena.env(l.env).vertex.is_some()
        && arena.env(r.env).vertex.is_some()
    {
        return true;
    }
    same_expression((*le, l.env, 0), (*re, r.env, 0), arena, hir)
}

fn same_expression(
    a: (HirExprId, EnvId, u16),
    b: (HirExprId, EnvId, u16),
    arena: &EvalArena,
    hir: Option<&HirArena>,
) -> bool {
    let valid_literal = |s: &rscue_hir::HirStruct| {
        s.dynamic_fields.is_empty()
            && s.patterns.is_empty()
            && s.lets.is_empty()
            && s.aliases.is_empty()
            && s.comprehensions.is_empty()
            && s.embeddings.is_empty()
            && s.ellipses.is_empty()
            && s.attrs.is_empty()
    };
    let Some(hir) = hir else { return false };
    let mut pending = SmallVec::<[(HirExprId, HirExprId, u16); 4]>::new();
    pending.push((a.0, b.0, 0));
    use HirExpr::*;
    while let Some((l, r, nesting)) = pending.pop() {
        match (hir.expr(l), hir.expr(r)) {
            (Null(_), Null(_)) | (Bottom(_), Bottom(_)) => {}
            (Bool { value: x, .. }, Bool { value: y, .. }) if x == y => {}
            (Int { value: x, .. }, Int { value: y, .. }) if x == y => {}
            (Float { value: x, .. }, Float { value: y, .. }) if x == y => {}
            (String { value: x, .. }, String { value: y, .. }) if x == y => {}
            (Ref { reference: x, .. }, Ref { reference: y, .. }) if x == y => {
                let depth = match *x {
                    ResolvedRef::Universe(_) | ResolvedRef::Import { .. } => continue,
                    ResolvedRef::Field { depth, .. }
                    | ResolvedRef::SelfValue { depth }
                    | ResolvedRef::Let { depth, .. } => depth,
                    ResolvedRef::Alias { .. } => return false,
                };
                // References to the same printed name may resolve to
                // different slots, especially across loop iterations.
                let scope = |(_, env, aliases)| {
                    let depth = depth.checked_sub(aliases)?.checked_sub(nesting)?;
                    walk_env_depth(env, depth, arena)
                };
                let Some(owner) = scope(a) else { return false };
                if Some(owner) != scope(b) {
                    return false;
                }
            }
            (Bound { op: x, expr: u, .. }, Bound { op: y, expr: v, .. }) if x == y => {
                pending.push((*u, *v, nesting))
            }
            (Unary { op: x, expr: u, .. }, Unary { op: y, expr: v, .. }) if x == y => {
                pending.push((*u, *v, nesting))
            }
            (
                Binary {
                    op: x,
                    lhs: lx,
                    rhs: rx,
                    ..
                },
                Binary {
                    op: y,
                    lhs: ly,
                    rhs: ry,
                    ..
                },
            ) if x == y => {
                pending.push((*lx, *ly, nesting));
                pending.push((*rx, *ry, nesting));
            }
            (Disjunction { arms: x, .. }, Disjunction { arms: y, .. }) => {
                let (x, y) = (hir.disjunction_arms(*x), hir.disjunction_arms(*y));
                if x.len() != y.len() {
                    return false;
                }
                for (a, b) in x.iter().zip(y) {
                    if a.is_default != b.is_default {
                        return false;
                    }
                    pending.push((a.expr, b.expr, nesting));
                }
            }
            (Struct { struct_id: x, .. }, Struct { struct_id: y, .. }) => {
                let (x, y) = (hir.hir_struct(*x), hir.hir_struct(*y));
                if !valid_literal(x)
                    || !valid_literal(y)
                    || x.closed_hash != y.closed_hash
                    || x.fields.len() != y.fields.len()
                {
                    return false;
                }
                for (&l, &r) in hir
                    .field_list(x.fields)
                    .iter()
                    .zip(hir.field_list(y.fields))
                {
                    let (l, r) = (hir.field(l), hir.field(r));
                    if l.label != r.label || l.conjuncts.len() != r.conjuncts.len() {
                        return false;
                    }
                    for (lc, rc) in hir
                        .field_conjuncts(l.conjuncts)
                        .iter()
                        .zip(hir.field_conjuncts(r.conjuncts))
                    {
                        if lc.constraint != rc.constraint
                            || !lc.attrs.is_empty()
                            || !rc.attrs.is_empty()
                        {
                            return false;
                        }
                        pending.push((lc.value, rc.value, nesting + 1));
                    }
                }
            }
            (
                List {
                    elems: x,
                    ellipsis: xt,
                    closed_hash: xc,
                    open_by_default: xo,
                    ..
                },
                List {
                    elems: y,
                    ellipsis: yt,
                    closed_hash: yc,
                    open_by_default: yo,
                    ..
                },
            ) if xc == yc && xo == yo => {
                let (xs, ys) = (hir.expr_list(*x), hir.expr_list(*y));
                if xs.len() != ys.len() {
                    return false;
                }
                pending.extend(
                    xs.iter()
                        .copied()
                        .zip(ys.iter().copied())
                        .map(|(x, y)| (x, y, nesting)),
                );
                match (xt.map(|t| t.ty), yt.map(|t| t.ty)) {
                    (None, None) | (Some(None), Some(None)) => {}
                    (Some(Some(x)), Some(Some(y))) => pending.push((x, y, nesting)),
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    true
}
