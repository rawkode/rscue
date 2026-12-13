//! Compare disjuncts without forgetting which value permits more fields.
use std::cmp::Ordering;

use rscue_core::CueNumericOps;
use rscue_hir::{HirArena, HirBinaryOp, HirExpr, ResolvedRef};
use rscue_parser::FieldConstraint;

use super::{branches_equivalent, patterns};
use crate::graph::{ConjunctSource, EvalArena, EvalState, FieldSlot, StructData, VertexValue};

pub(super) fn same_field(
    a: &FieldSlot,
    b: &FieldSlot,
    arena: &EvalArena,
    ops: &CueNumericOps,
    hir: Option<&HirArena>,
) -> bool {
    if a.constraint != b.constraint {
        return false;
    }
    if a.value == b.value || (forbidden(a, arena, hir) && forbidden(b, arena, hir)) {
        return true;
    }
    let (a, b) = (arena.vertex(a.value), arena.vertex(b.value));
    if a.state != EvalState::Evaluated || b.state != EvalState::Evaluated {
        return patterns::same_deferred_field(a, b, arena, hir);
    }
    branches_equivalent(&a.value, &b.value, arena, ops, hir)
}

fn forbidden(field: &FieldSlot, arena: &EvalArena, hir: Option<&HirArena>) -> bool {
    if !field.label.is_regular() || field.constraint != FieldConstraint::Optional {
        return false;
    }
    let v = arena.vertex(field.value);
    match v.state {
        EvalState::Unstarted => hir.is_some_and(|hir| {
            v.conjuncts.iter().any(|c| {
                let ConjunctSource::Expr(e) = c.source else {
                    return false;
                };
                match hir.expr(e) {
                    HirExpr::Bottom(_) => true,
                    HirExpr::Binary {
                        op: HirBinaryOp::And,
                        lhs,
                        rhs,
                        ..
                    } => {
                        let universe = |id| match hir.expr(id) {
                            HirExpr::Ref {
                                reference: ResolvedRef::Universe(sym),
                                ..
                            } => Some(crate::eval_ops::eval_universe(*sym)),
                            _ => None,
                        };
                        universe(*lhs)
                            .zip(universe(*rhs))
                            .is_some_and(|(x, y)| super::quick_branches_disjoint(&x, &y, arena))
                    }
                    _ => false,
                }
            })
        }),
        EvalState::Evaluated => {
            matches!(&v.value, VertexValue::Bottom(b) if !b.kind.is_unresolved())
        }
        _ => false,
    }
}

fn rejects(s: &StructData, field: &FieldSlot) -> bool {
    s.closed_sets.iter().any(|cs| {
        !cs.is_open && !cs.allowed_fields.contains(&field.label) && cs.patterns.is_empty()
    })
}

/// A closed literal can be redundant beside the same open literal. One
/// alternative must be at least as permissive at every level. If two
/// different subtrees are wider, neither branch may be discarded.
pub(super) fn wider_struct(
    a: &VertexValue,
    b: &VertexValue,
    arena: &EvalArena,
    ops: &CueNumericOps,
    hir: Option<&HirArena>,
) -> Option<Ordering> {
    let (VertexValue::Struct(a), VertexValue::Struct(b)) = (a, b) else {
        return None;
    };
    if [a, b].iter().any(|s| {
        !s.patterns.is_empty()
            || !s.validators.is_empty()
            || !s.dynamic_fields.is_empty()
            || s.pending_fields.is_some()
            || s.embedded_scalar.is_some()
            || s.closed_sets.iter().any(|cs| {
                !cs.is_open
                    && (!cs.patterns.is_empty()
                        || cs
                            .allowed_fields
                            .iter()
                            .any(|&label| s.get_field(label).is_none()))
            })
    }) {
        return None;
    }
    let openness = |s: &StructData| (s.closed_sets.iter().all(|cs| cs.is_open), s.has_ellipsis);
    let mut order = openness(a).cmp(&openness(b));
    let mut common = 0;
    for field in &a.fields {
        if let Some(other) = b.get_field(field.label) {
            common += 1;
            if same_field(field, other, arena, ops, hir) {
                continue;
            }
            if field.constraint != other.constraint {
                return None;
            }
            let nested = wider_struct(
                &arena.vertex(field.value).value,
                &arena.vertex(other.value).value,
                arena,
                ops,
                hir,
            )?;
            if nested != Ordering::Equal {
                if order != Ordering::Equal && order != nested {
                    return None;
                }
                order = nested;
            }
        } else if !rejects(b, field) || !forbidden(field, arena, hir) {
            return None;
        }
    }
    if common < b.fields.len()
        && b.fields.iter().any(|field| {
            a.get_field(field.label).is_none()
                && (!rejects(a, field) || !forbidden(field, arena, hir))
        })
    {
        return None;
    }
    Some(order)
}
