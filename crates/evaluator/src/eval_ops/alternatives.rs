//! Cycles made solely of conjunctions and alternatives can be evaluated
//! from the unconstrained value, then narrowed by their other conjuncts.
use super::*;

pub(super) fn defer<R>(path: &[VertexId], state: &mut EngineState<'_, R>) -> bool {
    let Some((&root, readers)) = path.split_first() else {
        return false;
    };
    let mut has_choice = false;
    for &v in path {
        let node = state.arena.vertex(v);
        if node.is_definition || node.state != EvalState::Evaluating || node.conjuncts.is_empty() {
            return false;
        }
        for c in &node.conjuncts {
            let ConjunctSource::Expr(expr) = c.source else {
                return false;
            };
            if !positive(expr, state.hir, &mut has_choice) {
                return false;
            }
        }
    }
    if !has_choice {
        return false;
    }
    for &reader in readers {
        if !state.deferred_references.contains(&(root, reader)) {
            state.deferred_references.push((root, reader));
        }
    }
    true
}

// Restrict the initial approximation to ordinary fields, meets and
// unmarked joins with literal leaves. A selector, computed expression
// or nested reference may require a concrete value or introduce a
// structural cycle, so those keep the usual cycle checks.
fn positive(expr: HirExprId, hir: &HirArena, choice: &mut bool) -> bool {
    let mut pending: SmallVec<[(HirExprId, bool); 8]> = smallvec::smallvec![(expr, false)];
    while let Some((id, nested)) = pending.pop() {
        match *hir.expr(id) {
            HirExpr::Null(_)
            | HirExpr::Bool { .. }
            | HirExpr::Int { .. }
            | HirExpr::Float { .. }
            | HirExpr::Bytes { .. }
            | HirExpr::String { .. }
            | HirExpr::Ref {
                reference: ResolvedRef::Universe(_),
                ..
            } => {}
            HirExpr::Ref {
                reference: ResolvedRef::Field { .. },
                ..
            } if !nested => {}
            HirExpr::Binary {
                op: HirBinaryOp::And,
                lhs,
                rhs,
                ..
            } => {
                pending.push((lhs, nested));
                pending.push((rhs, nested));
            }
            HirExpr::Disjunction {
                arms,
                has_defaults: false,
                ..
            } => {
                *choice |= !nested;
                pending.extend(hir.disjunction_arms(arms).iter().map(|a| (a.expr, nested)));
            }
            HirExpr::Struct { struct_id, .. } => {
                let st = hir.hir_struct(struct_id);
                if !st.dynamic_fields.is_empty()
                    || !st.patterns.is_empty()
                    || !st.embeddings.is_empty()
                    || !st.comprehensions.is_empty()
                    || !st.ellipses.is_empty()
                {
                    return false;
                }
                for &field in hir.field_list(st.fields) {
                    pending.extend(
                        hir.field_conjuncts(hir.field(field).conjuncts)
                            .iter()
                            .map(|c| (c.value, true)),
                    );
                }
            }
            _ => return false,
        }
    }
    true
}
