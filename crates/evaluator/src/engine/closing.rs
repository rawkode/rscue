//! The hidden closing operations preserve the origin of a spread on
//! individual alternatives and can postpone guards until unification.
use std::sync::Arc;

use rscue_core::Span;
use rscue_hir::{HirArena, HirExpr, HirExprId, HirStructId, ResolvedRef, UniverseSymbol};

use super::{inherit_selected_children, is_definition_reference};
use crate::graph::{CloseMode, CloseStrength, EvalArena, VertexValue};

fn symbol(func: HirExprId, hir: &HirArena) -> Option<UniverseSymbol> {
    if let HirExpr::Ref {
        reference: ResolvedRef::Universe(sym),
        ..
    } = hir.expr(func)
    {
        Some(*sym)
    } else {
        None
    }
}

/// The closing builtins operate on syntax. A reference to a struct cannot
/// substitute for the literal that supplies the closed set.
pub(crate) fn argument_mode(
    sym: UniverseSymbol,
    args: &[HirExprId],
    hir: &HirArena,
) -> Result<CloseMode, String> {
    let name = sym.canonical_name();
    let &[arg] = args else {
        let count = args.len();
        let problem = if count == 0 { "not enough" } else { "too many" };
        return Err(format!(
            "{problem} arguments in call to {name} (have {count}, want 1)"
        ));
    };
    let mut kinds = "a struct or list literal";
    match hir.expr(arg) {
        HirExpr::List { .. } if sym == UniverseSymbol::CloseAll => {
            return Ok(CloseMode::RecursiveClosed {
                allow_embedding_siblings: false,
            });
        }
        HirExpr::Struct { .. } | HirExpr::List { .. } => return Ok(CloseMode::Open),
        HirExpr::Call { func, .. } if sym == UniverseSymbol::Reclose => {
            if symbol(*func, hir) == Some(UniverseSymbol::Close) {
                return Ok(CloseMode::Open);
            }
            kinds = "a struct or list literal, or a close() call";
        }
        _ => {}
    }
    Err(format!("error in call to {name}: argument must be {kinds}"))
}

/// A guard or dynamic label can become concrete only after the caller
/// contributes its fields. Keep such a literal as a recipe. Direct definition
/// spreads have a known strength. Other spreads can require a partial
/// evaluation, and a disjunction needs the per-alternative path instead.
pub(super) fn late_literal(
    func: HirExprId,
    args: &[HirExprId],
    outer: CloseMode,
    hir: &HirArena,
) -> Option<LateLiteral> {
    let sym @ (UniverseSymbol::CloseAll | UniverseSymbol::Reclose) = symbol(func, hir)? else {
        return None;
    };
    let &[arg] = args else {
        return None;
    };
    let (literal, shallow) = match hir.expr(arg) {
        HirExpr::Call {
            func,
            args,
            ellipsis: None,
            ..
        } if sym == UniverseSymbol::Reclose
            && symbol(*func, hir) == Some(UniverseSymbol::Close) =>
        {
            let &[inner] = hir.expr_list(*args) else {
                return None;
            };
            (inner, true)
        }
        _ => (arg, false),
    };
    let HirExpr::Struct { struct_id, span } = *hir.expr(literal) else {
        return None;
    };
    let st = hir.hir_struct(struct_id);
    if st.comprehensions.is_empty() && st.dynamic_fields.is_empty() {
        return None;
    }
    let spreads = hir.expr_list(st.embeddings);
    let mut mode = if shallow {
        CloseMode::ShallowClosed
    } else {
        outer
    };
    let mut probe = None;
    let definitions = !spreads.is_empty()
        && spreads.iter().all(|&id| match hir.expr(id) {
            HirExpr::PostfixOpen { expr, .. } => is_definition_reference(*expr, hir),
            _ => false,
        });
    if sym == UniverseSymbol::CloseAll || definitions {
        mode = CloseMode::RecursiveClosed {
            allow_embedding_siblings: false,
        };
    } else if !spreads.is_empty() {
        probe = Some(literal);
    }
    Some(LateLiteral {
        struct_id,
        mode,
        span,
        probe,
    })
}

pub(super) struct LateLiteral {
    pub struct_id: HirStructId,
    pub mode: CloseMode,
    pub span: Span,
    pub probe: Option<HirExprId>,
}

/// Returns whether the caller should also close the top level. Work on a
/// private copy so a later use of the operand still sees its original fields.
pub(crate) fn restore_children(
    sym: UniverseSymbol,
    value: &mut VertexValue,
    arena: &mut EvalArena,
    hir: &HirArena,
) -> bool {
    if sym == UniverseSymbol::Close {
        return true;
    }
    let VertexValue::Struct(st) = value else {
        return sym == UniverseSymbol::CloseAll;
    };
    if sym == UniverseSymbol::Reclose {
        match st.close_strength {
            CloseStrength::Open => return false,
            CloseStrength::Shallow => return true,
            CloseStrength::Recursive => {}
        }
    }
    let st = Arc::make_mut(st);
    st.close_strength = CloseStrength::Recursive;
    // A literal tail opens just this level. An open spread also leaves
    // unrelated children outside the spread's recursive boundary.
    let spread_only = st.has_ellipsis
        && st
            .origin_structs
            .first()
            .is_none_or(|&id| !hir.hir_struct(id).has_ellipsis);
    inherit_selected_children(
        st,
        CloseMode::InheritedClosed {
            allow_embedding_siblings: false,
        },
        arena,
        spread_only,
    );
    true
}
