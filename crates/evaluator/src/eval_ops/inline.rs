//! Re-entry through an inline selection such as `(f & {n: N}).out`.
//!
//! Unification constructs a fresh receiver on each invocation. Vertex
//! identity alone cannot detect a recursive application. Compare active
//! lexical calls, allowing progress through changing input bindings.
use rscue_core::{BottomKind, CueNumericOps};
use rscue_hir::{HirBinaryOp, HirExpr, HirExprId, ScopeKind};

use super::scope_contains_vertex;
use crate::engine::EngineState;
use crate::graph::{ConjunctSource, EnvId, EvalArena, SlotSource, VertexId, VertexValue};
use crate::lattice::vertex_values_structurally_equal;

#[derive(Debug, Clone, Copy)]
pub(crate) struct InlineSelection {
    site: HirExprId,
    receiver: VertexId,
    caller: EnvId,
}

impl InlineSelection {
    pub(super) fn check<R>(
        site: HirExprId,
        base: HirExprId,
        receiver: VertexId,
        caller: EnvId,
        reader: Option<VertexId>,
        state: &EngineState<'_, R>,
    ) -> Result<Option<Self>, BottomKind> {
        if !matches!(state.arena.vertex(receiver).value, VertexValue::Struct(_)) {
            return Ok(None);
        }
        let mut root = base;
        while let HirExpr::Selector { base, .. } = *state.hir.expr(root) {
            root = base;
        }
        let HirExpr::Binary {
            op: HirBinaryOp::And,
            lhs,
            rhs,
            ..
        } = *state.hir.expr(root)
        else {
            return Ok(None);
        };
        if ![lhs, rhs].into_iter().any(|expr| {
            matches!(
                *state.hir.expr(expr), HirExpr::Struct { struct_id, .. }
                    if !state.hir.hir_struct(struct_id).fields.is_empty()
            )
        }) {
            return Ok(None);
        }

        let mut scope = caller;
        for previous in state.inline_selections.iter().rev() {
            // A call that reads a previous result can use exactly the same
            // bindings, but it is outside that call's receiver.
            if !scope_contains_vertex(scope, previous.receiver, &state.arena) {
                break;
            }
            if previous.site == site && !changed_bindings(caller, previous.caller, &state.arena) {
                // Reading a projected scalar in an expression can still be
                // resolved by a sibling constraint. It adds no structure.
                let scalar_read = root != base
                    && reader.is_some_and(|reader| {
                        state.arena.vertex(reader).conjuncts.iter().any(|c| {
                            matches!(
                                c.source, ConjunctSource::Expr(id)
                                    if matches!(state.hir.expr(id), HirExpr::Binary {op, ..}
                                        if *op != HirBinaryOp::And)
                            )
                        })
                    });
                return Err(if scalar_read {
                    BottomKind::Cycle
                } else {
                    BottomKind::StructuralCycle
                });
            }
            scope = previous.caller;
        }
        Ok(Some(Self {
            site,
            receiver,
            caller,
        }))
    }
}

// Compare live slots only. Evaluating an unreferenced let here can itself
// trigger re-entry or force an otherwise unused, invalid field.
fn changed_bindings(mut left: EnvId, mut right: EnvId, arena: &EvalArena) -> bool {
    while left != right {
        let (a, b) = (arena.env(left), arena.env(right));
        if a.hir_struct != b.hir_struct || a.kind != b.kind {
            break;
        }
        for ((slot1, x), (slot2, y)) in a.lets.iter().zip(&b.lets) {
            if slot1 != slot2 {
                continue;
            }
            let (x, y) = match (x, y) {
                (SlotSource::Vertex(x), SlotSource::Vertex(y))
                    if a.kind == ScopeKind::ComprehensionClause && x != y =>
                {
                    return true;
                }
                (SlotSource::Vertex(x), SlotSource::Vertex(y))
                | (
                    SlotSource::LetExpr {
                        cached: Some(x), ..
                    },
                    SlotSource::LetExpr {
                        cached: Some(y), ..
                    },
                ) => (x, y),
                (SlotSource::Int(x), SlotSource::Int(y)) if x != y => return true,
                (SlotSource::String(x), SlotSource::String(y)) if x != y => return true,
                _ => continue,
            };
            let (x, y) = (&arena.vertex(*x).value, &arena.vertex(*y).value);
            match (x, y) {
                (VertexValue::List(a), VertexValue::List(b)) if a.elems.len() != b.elems.len() => {
                    return true;
                }
                (VertexValue::Struct(a), VertexValue::Struct(b))
                    if a.origin_structs != b.origin_structs =>
                {
                    return true;
                }
                (x, y)
                    if x.is_concrete_scalar()
                        && y.is_concrete_scalar()
                        && vertex_values_structurally_equal(
                            x,
                            y,
                            arena,
                            &CueNumericOps::default(),
                        ) == Some(false) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        let (Some(x), Some(y)) = (a.parent, b.parent) else {
            break;
        };
        left = x;
        right = y;
    }
    false
}
