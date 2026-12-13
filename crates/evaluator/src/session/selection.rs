//! Record the path of a simple expression selector while its resolved HIR
//! and the source declarations are both available. Do not evaluate anything.
use rscue_core::{LabelId, Span, Spanned, diag::push_field};
use rscue_hir::{HirArena, HirExpr, ResolvedRef};
use smallvec::SmallVec;

use crate::graph::{ConjunctSource, EvalArena, VertexId, VertexValue};

enum Step<'a> {
    Field(LabelId),
    String(&'a str),
    Index(usize),
}

pub(super) fn origin(
    arena: &EvalArena,
    hir: &HirArena,
    root: VertexId,
    selection: VertexId,
) -> Option<(String, Span)> {
    let ConjunctSource::Expr(mut expr) = arena.vertex(selection).conjuncts.first()?.source else {
        return None;
    };
    let mut steps = SmallVec::<[Step; 4]>::new();
    loop {
        match hir.expr(expr) {
            HirExpr::Ref {
                reference: ResolvedRef::Field { label, .. },
                ..
            } => {
                steps.push(Step::Field(*label));
                break;
            }
            HirExpr::Selector { base, label, .. } => {
                steps.push(Step::Field(*label));
                expr = *base;
            }
            HirExpr::Index { base, index, .. } => {
                steps.push(match hir.expr(*index) {
                    HirExpr::String { value, .. } => Step::String(hir.str(*value)),
                    HirExpr::Int { value, .. } => Step::Index(value.to_i64()?.try_into().ok()?),
                    _ => return None,
                });
                expr = *base;
            }
            _ => return None,
        }
    }
    let mut path = String::new();
    let mut at = root;
    for step in steps.into_iter().rev() {
        at = match (&arena.vertex(at).value, step) {
            (VertexValue::Struct(s), Step::Field(label)) => {
                push_field(&mut path, hir.label(label));
                s.get_field(label)?.value
            }
            (VertexValue::Struct(s), Step::String(key)) => {
                push_field(&mut path, key);
                s.fields
                    .iter()
                    .find(|f| f.label.is_regular() && hir.label(f.label) == key)?
                    .value
            }
            (VertexValue::List(l), Step::Index(i)) => {
                use std::fmt::Write;
                let _ = write!(path, ".{i}");
                *l.elems.get(i)?
            }
            _ => return None,
        };
    }
    let v = arena.vertex(at);
    let span = v
        .conjuncts
        .iter()
        .find_map(|c| match c.source {
            ConjunctSource::Expr(e) => Some(hir.expr(e).span()),
            _ => None,
        })
        .unwrap_or(v.span);
    Some((path, span))
}
