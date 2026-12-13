//! Visit sibling values in dependency order. For example, choosing a
//! branch of a pattern such as `[string]: #A | #B` can require a list
//! of sibling values to be fully evaluated first. Reverse declaration
//! order would otherwise turn a flat map into a recursive evaluation as
//! deep as the map is wide.
use crate::graph::{ConjunctSource, EvalArena, EvalState, StructData, VertexId, order};
use rscue_hir::{HirArena, HirBinaryOp, HirExpr, HirExprId, HirStructId, ResolvedRef};
use rscue_parser::FieldConstraint;
use smallvec::SmallVec;

type Expressions = SmallVec<[(HirExprId, u16); 8]>;

pub(super) fn dependency_order(
    id: VertexId,
    st: &StructData,
    arena: &EvalArena,
    hir: &HirArena,
) -> Option<Vec<usize>> {
    // Small objects have no index and cannot form deep sibling chains.
    let index = st.field_index.as_ref()?;
    let mut edges = None;
    let mut work = Expressions::new();
    for (reader, slot) in st.fields.iter().enumerate() {
        if !slot.label.is_regular() || slot.constraint == FieldConstraint::Optional {
            continue;
        }
        let vertex = arena.vertex(slot.value);
        if vertex.state != EvalState::Unstarted {
            continue;
        }
        for c in &vertex.conjuncts {
            if arena.env(c.env).vertex != Some(id) {
                continue;
            }
            match c.source {
                ConjunctSource::Expr(expr) => work.push((expr, 0)),
                ConjunctSource::Struct(s) => fields(&mut work, hir, s, 1),
                _ => {}
            }
        }

        // Only statically required reads contribute edges. Do not follow
        // guards or disjunction branches that might never be evaluated.
        while let Some((expr, depth)) = work.pop() {
            let label = match *hir.expr(expr) {
                HirExpr::Ref {
                    reference: ResolvedRef::Field { depth: d, label },
                    ..
                } if d == depth => label,
                HirExpr::Selector { base, label, .. } => {
                    if matches!(*hir.expr(base), HirExpr::Ref {reference: ResolvedRef::SelfValue {depth:d},..} if d==depth)
                    {
                        label
                    } else {
                        work.push((base, depth));
                        continue;
                    }
                }
                HirExpr::Struct { struct_id, .. } => {
                    fields(&mut work, hir, struct_id, depth + 1);
                    continue;
                }
                HirExpr::List { elems, .. } => {
                    work.extend(hir.expr_list(elems).iter().map(|&e| (e, depth)));
                    continue;
                }
                HirExpr::Binary { op, lhs, rhs, .. } => {
                    work.push((lhs, depth));
                    if !matches!(op, HirBinaryOp::LogAnd | HirBinaryOp::LogOr) {
                        work.push((rhs, depth));
                    }
                    continue;
                }
                HirExpr::ValueAlias { expr, .. } => {
                    work.push((expr, depth + 1));
                    continue;
                }
                _ => continue,
            };
            let Some(&writer) = index.get(&label) else {
                continue;
            };
            if writer == reader
                || !label.is_regular()
                || st.fields[writer].constraint == FieldConstraint::Optional
            {
                continue;
            }
            // Until the first forward reference the existing order
            // satisfies every edge. The ready queue prefers low indices.
            if writer > reader && edges.is_none() {
                edges = Some(vec![order::Edges::new(); st.fields.len()]);
            }
            if let Some(edges) = &mut edges {
                edges[writer].push(reader);
            }
        }
    }
    // Cycles need ordinary demand-driven evaluation. The permutation
    // never changes iteration or exported field order.
    order::topological(&edges?, |i| i)
}

fn fields(work: &mut Expressions, hir: &HirArena, sid: HirStructId, depth: u16) {
    for &f in hir.field_list(hir.hir_struct(sid).fields) {
        let f = hir.field(f);
        if f.constraint != FieldConstraint::Optional && f.label.is_regular() {
            work.extend(
                hir.field_conjuncts(f.conjuncts)
                    .iter()
                    .map(|c| (c.value, depth)),
            );
        }
    }
}
