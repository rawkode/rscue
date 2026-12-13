//! Recover operand locations on failed unification without storing locations on
//! every successful scalar value and snapshot.
mod literal;

use super::{
    ConjunctSource, EngineState, HirBinaryOp, HirExpr, ResolvedRef, Span, VertexId, VertexValue,
};
use crate::error::BottomPayload;
use crate::lattice::{diagnostic_value, kind_label};
use rscue_core::Spanned;
use smallvec::SmallVec;

type Locations = SmallVec<[Span; 4]>;

#[cold]
pub(super) fn conflict<R>(
    err: &mut BottomPayload,
    lhs: (&VertexValue, Option<VertexId>),
    rhs: (&VertexValue, Option<VertexId>),
    state: &EngineState<'_, R>,
) {
    let mut locations = Locations::new();
    let bound = [lhs.0, rhs.0].iter().any(|value| {
        let bounds = match value {
            VertexValue::Bound(b) => b.constraints.as_slice(),
            VertexValue::Int { bounds, .. }
            | VertexValue::Float { bounds, .. }
            | VertexValue::Number { bounds, .. }
            | VertexValue::String { bounds, .. }
            | VertexValue::Bytes { bounds, .. } => bounds.as_slice(),
            _ => &[],
        };
        bounds.iter().any(|b| b.span == err.span)
    });
    if bound {
        // The bound checker identifies the exact constraint that failed.
        // Other constraints on the same field are not part of this error.
        locations.push(err.span);
        for (value, id) in [lhs, rhs] {
            if value.is_concrete_scalar() {
                operand(&mut locations, value, id, state);
            }
        }
    } else {
        operand(&mut locations, lhs.0, lhs.1, state);
        let middle = locations.len();
        operand(&mut locations, rhs.0, rhs.1, state);
        if let Some(id) = state.current_eval_vertex {
            let mut reference_sites = Locations::new();
            let mut direct = [false; 2];
            let mut display = literal::Conflict::new(&err.message, lhs.0, rhs.0);
            visit_conjuncts(id, state, |e| {
                if is_reference(e) {
                    reference_sites.push(e.span());
                } else {
                    let matches = [
                        locations[..middle].contains(&e.span()),
                        locations[middle..].contains(&e.span()),
                    ];
                    direct[0] |= matches[0];
                    direct[1] |= matches[1];
                    if let Some(display) = &mut display {
                        display.observe(matches, e, state.hir);
                    }
                }
            });
            // A reference to a struct supplies a recipe for its children.
            // Retain the use site when only one operand is in this literal.
            let vertex = state.arena.vertex(id);
            if reference_sites.is_empty()
                && let Some(parent) = vertex
                    .conjuncts
                    .first()
                    .and_then(|c| state.arena.env(c.env).vertex)
                && parent != id
            {
                let parent = state
                    .eval_delegations
                    .iter()
                    .rev()
                    .find_map(|&(child, owner)| (child == parent).then_some(owner))
                    .unwrap_or(parent);
                visit_conjuncts(parent, state, |e| {
                    if is_reference(e) {
                        reference_sites.push(e.span());
                    }
                });
                if !reference_sites.is_empty() {
                    let local = |span: &Span| {
                        state.arena.vertex(parent).conjuncts.iter().any(|c| {
                            c.span.file == span.file
                                && c.span.start <= span.start
                                && span.end <= c.span.end
                        })
                    };
                    direct = [
                        locations[..middle].iter().any(local),
                        locations[middle..].iter().any(local),
                    ];
                }
            }
            if let Some(display) = display {
                display.update(&mut err.message, direct, !reference_sites.is_empty());
            }
            if !direct[0] || !direct[1] {
                // CUE applies a local literal before a referenced value. Keep
                // the evaluator's actual unification order unchanged.
                if !direct[0]
                    && direct[1]
                    && !reference_sites.is_empty()
                    && err.message.starts_with("conflicting values ")
                    && kind_label(lhs.0) == kind_label(rhs.0)
                    && lhs.0.is_concrete_scalar()
                    && rhs.0.is_concrete_scalar()
                {
                    err.message = format!(
                        "conflicting values {} and {}",
                        diagnostic_value(lhs.0),
                        diagnostic_value(rhs.0)
                    );
                }
                locations.extend(reference_sites);
            }
        }
    }
    locations.retain(|s| !s.is_dummy());
    // A failed validator is defined at the call, even if the data
    // occurred first. Retain the other operand as a secondary location.
    let primary = if bound {
        Some(err.span)
    } else {
        [lhs, rhs].into_iter().find_map(|(value, id)| {
            if matches!(value, VertexValue::Validator(_)) {
                operand_span(value, id, state)
            } else {
                None
            }
        })
    };
    locations.sort_unstable_by_key(|s| {
        (
            primary.is_some_and(|p| *s != p),
            s.file.raw(),
            s.start,
            s.end,
        )
    });
    locations.dedup_by_key(|s| (s.file, s.start));
    if let Some((&first, rest)) = locations.split_first() {
        err.span = first;
        if !rest.is_empty() {
            err.context_mut().related.extend_from_slice(rest);
        }
    }
}

#[cold]
pub(super) fn operand_span<R>(
    value: &VertexValue,
    id: Option<VertexId>,
    state: &EngineState<'_, R>,
) -> Option<Span> {
    let mut locations = Locations::new();
    operand(&mut locations, value, id, state);
    locations.into_iter().find(|s| !s.is_dummy())
}

fn operand<R>(
    out: &mut Locations,
    value: &VertexValue,
    id: Option<VertexId>,
    state: &EngineState<'_, R>,
) {
    if let Some(id) = id {
        let vertex = state.arena.vertex(id);
        if vertex.conjuncts.is_empty() {
            out.push(vertex.span);
        } else {
            for c in &vertex.conjuncts {
                out.push(match c.source {
                    ConjunctSource::Expr(expr) => state.hir.expr(expr).span(),
                    ConjunctSource::Struct(id) => {
                        let source = state.hir.hir_struct(id).span;
                        if source.is_dummy()
                            || state
                                .sources
                                .and_then(|map| map.dyn_file(source.file))
                                .is_some_and(|file| file.is_embedded())
                        {
                            source
                        } else {
                            c.span
                        }
                    }
                    _ => c.span,
                });
            }
        }
    } else if let Some(id) = state.current_eval_vertex {
        // A folded conjunction no longer has a vertex of its own. Prefer
        // the literal that fixed its value over any matching type constraint.
        visit_conjuncts(id, state, |e| {
            let matches = match (e, value) {
                (
                    HirExpr::Int { value, .. },
                    VertexValue::Int {
                        concrete: Some(v), ..
                    },
                ) => v == value,
                (
                    HirExpr::Float { value, .. },
                    VertexValue::Float {
                        concrete: Some(v), ..
                    },
                ) => v == value,
                (HirExpr::Bool { value, .. }, VertexValue::Bool(Some(v))) => v == value,
                (
                    HirExpr::String { value, .. },
                    VertexValue::String {
                        concrete: Some(v), ..
                    },
                ) => v == state.hir.str(*value),
                (
                    HirExpr::Bytes { value, .. },
                    VertexValue::Bytes {
                        concrete: Some(v), ..
                    },
                ) => v == state.hir.bytes(*value),
                (HirExpr::Null(_), VertexValue::Null) => true,
                (
                    HirExpr::Ref {
                        reference: ResolvedRef::Universe(symbol),
                        ..
                    },
                    value,
                ) if !value.is_concrete_scalar() => symbol.canonical_name() == kind_label(value),
                _ => false,
            };
            if matches {
                out.push(e.span());
            }
        });
    }
}

fn is_reference(expr: &HirExpr) -> bool {
    match expr {
        HirExpr::Ref { reference, .. } => !matches!(reference, ResolvedRef::Universe(_)),
        HirExpr::Selector { .. } | HirExpr::Index { .. } => true,
        _ => false,
    }
}

fn visit_conjuncts<R>(id: VertexId, state: &EngineState<'_, R>, mut visit: impl FnMut(&HirExpr)) {
    let mut stack = SmallVec::<[_; 4]>::new();
    for c in &state.arena.vertex(id).conjuncts {
        if let ConjunctSource::Expr(expr) = c.source {
            stack.push(expr);
            while let Some(id) = stack.pop() {
                match state.hir.expr(id) {
                    HirExpr::Binary {
                        op: HirBinaryOp::And,
                        lhs,
                        rhs,
                        ..
                    } => {
                        stack.push(*rhs);
                        stack.push(*lhs);
                    }
                    expr => visit(expr),
                }
            }
        }
    }
}

/// Keep the first conflict as the main cause while recording other concrete
/// declarations that independently disagree with the same fixed scalar.
/// Do not force lazy declarations or invoke validators just for diagnostics.
#[cold]
pub(super) fn additional_conflicts<R>(
    first: &mut BottomPayload,
    fixed: (&VertexValue, Option<VertexId>),
    remaining: &[VertexId],
    state: &EngineState<'_, R>,
) {
    let mut causes = Vec::new();
    for &id in remaining {
        let other = &state.arena.vertex(id).value;
        if !other.is_concrete_scalar()
            || kind_label(fixed.0) != kind_label(other)
            || !crate::lattice::quick_branches_disjoint(fixed.0, other, &state.arena)
        {
            continue;
        }
        let mut extra = BottomPayload::new(
            rscue_core::BottomKind::Conflict,
            format!(
                "conflicting values {} and {}",
                diagnostic_value(other),
                diagnostic_value(fixed.0)
            ),
            first.span,
        );
        conflict(&mut extra, fixed, (other, Some(id)), state);
        if causes.is_empty() {
            causes.push(first.to_bottom_data());
        }
        causes.push(extra.to_bottom_data());
    }
    first.with_causes(false, causes);
}

#[cold]
pub(super) fn remaining_validators<R>(
    first: &mut BottomPayload,
    subject: &VertexValue,
    remaining: &[VertexId],
    state: &EngineState<'_, R>,
) {
    let constraints = remaining
        .iter()
        .filter_map(|&id| {
            let vertex = state.arena.vertex(id);
            let VertexValue::Validator(items) = &vertex.value else {
                return None;
            };
            Some(items.iter().map(move |v| (v.as_ref(), vertex.span)))
        })
        .flatten();
    crate::lattice::additional_validator_errors(
        first,
        subject,
        constraints,
        &state.arena,
        state.hir.interner(),
    );
}
