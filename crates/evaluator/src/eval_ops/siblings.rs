//! Visit sibling values in dependency order. For example, choosing a
//! branch of a pattern such as `[string]: #A | #B` can require a list
//! of sibling values to be fully evaluated first. Reverse declaration
//! order would otherwise turn a flat map into a recursive evaluation as
//! deep as the map is wide.
use crate::graph::{ConjunctSource, EvalArena, EvalState, StructData, VertexId, order};
use rscue_hir::{HirArena, HirBinaryOp, HirExpr, HirExprId, HirStructId, ResolvedRef};
use rscue_parser::FieldConstraint;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

type Expressions = SmallVec<[(HirExprId, u16); 8]>;

pub(super) fn dependency_order(
    id: VertexId,
    st: &StructData,
    arena: &EvalArena,
    hir: &HirArena,
) -> Option<Vec<usize>> {
    // Small objects have no index and cannot form deep sibling chains.
    st.field_index.as_ref()?;
    let reads = Reads { id, st, arena, hir };
    let mut edges = None;
    let mut work = Expressions::new();
    for reader in 0..st.fields.len() {
        reads.each(reader, &mut work, |writer| {
            // Until the first forward reference the existing order
            // satisfies every edge. The ready queue prefers low indices.
            if writer > reader && edges.is_none() {
                edges = Some(vec![order::Edges::new(); st.fields.len()]);
            }
            if let Some(edges) = &mut edges {
                edges[writer].push(reader);
            }
        });
    }
    // Cycles need ordinary demand-driven evaluation. The permutation
    // never changes iteration or exported field order.
    order::topological(&edges?, |i| i)
}

/// A selector reaches its field directly and can bypass materialization
/// of the containing struct. Visit only the transitive inputs of that
/// field. The selection must not force siblings on unrelated paths.
pub(super) fn prerequisites(
    id: VertexId,
    label: rscue_core::LabelId,
    arena: &EvalArena,
    hir: &HirArena,
) -> Option<Vec<VertexId>> {
    let crate::graph::VertexValue::Struct(st) = &arena.vertex(id).value else {
        return None;
    };
    let &start = st.field_index.as_ref()?.get(&label)?;
    let reads = Reads { id, st, arena, hir };
    let mut work = Expressions::new();
    let mut pending = SmallVec::<[(usize, bool); 8]>::new();
    let mut add_inputs = |reader, pending: &mut SmallVec<[(usize, bool); 8]>| {
        reads.each(reader, &mut work, |writer| {
            if arena.vertex(st.fields[writer].value).state == EvalState::Unstarted {
                pending.push((writer, false));
            }
        });
    };
    add_inputs(start, &mut pending);
    if pending.is_empty() {
        return None;
    }

    // Complete the plan before starting evaluation. A true back edge
    // belongs to normal cycle handling, not the acyclic fast path.
    let mut complete = FxHashMap::<usize, bool>::default();
    complete.insert(start, false);
    let mut inputs = Vec::new();
    while let Some((reader, leaving)) = pending.pop() {
        if leaving {
            inputs.push(st.fields[reader].value);
            complete.insert(reader, true);
            continue;
        }
        match complete.get(&reader) {
            Some(true) => continue,
            Some(false) => return None,
            None => {}
        }
        complete.insert(reader, false);
        pending.push((reader, true));
        add_inputs(reader, &mut pending);
    }
    Some(inputs)
}

struct Reads<'a> {
    id: VertexId,
    st: &'a StructData,
    arena: &'a EvalArena,
    hir: &'a HirArena,
}

impl Reads<'_> {
    fn each(&self, reader: usize, work: &mut Expressions, mut read: impl FnMut(usize)) {
        let Self { id, st, arena, hir } = *self;
        let Some(index) = st.field_index.as_ref() else {
            return;
        };
        let slot = &st.fields[reader];
        if !slot.label.is_regular() || slot.constraint == FieldConstraint::Optional {
            return;
        }
        let vertex = arena.vertex(slot.value);
        if vertex.state != EvalState::Unstarted {
            return;
        }
        for c in &vertex.conjuncts {
            if arena.env(c.env).vertex != Some(id) {
                continue;
            }
            match c.source {
                ConjunctSource::Expr(expr) => work.push((expr, 0)),
                ConjunctSource::Struct(s) => fields(work, hir, s, 1),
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
                    fields(work, hir, struct_id, depth + 1);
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
            read(writer);
        }
    }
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
