//! Products of disjunctions embedded together in one struct literal.
use rscue_core::CueNumericOps;
use rscue_hir::HirArena;
use smallvec::SmallVec;

use crate::graph::{EvalArena, StructData, VertexId};
use crate::lattice::branches_equivalent;

type Selections = SmallVec<[(bool, VertexId); 2]>;

pub(super) struct Candidate {
    pub data: StructData,
    pub chosen: Selections,
}

impl Candidate {
    pub fn extend(&self, data: StructData, id: VertexId, is_default: bool) -> Self {
        let mut chosen = self.chosen.clone();
        chosen.push((is_default, id));
        Self { data, chosen }
    }
}

/// Closedness is checked after all siblings have contributed their fields.
/// A choice only narrows the default set if a marked alternative survived.
pub(super) fn select_defaults(
    product: Vec<(Selections, VertexId)>,
    any_marked: bool,
    arena: &EvalArena,
    hir: &HirArena,
) -> Vec<(bool, VertexId)> {
    if !any_marked {
        return product.into_iter().map(|(_, id)| (false, id)).collect();
    }
    let mut required = SmallVec::<[usize; 4]>::new();
    if let Some((row, _)) = product.first() {
        for i in 0..row.len() {
            if product.iter().any(|(choices, _)| choices[i].0) {
                required.push(i);
            }
        }
    }
    let mut result = product
        .iter()
        .map(|(choices, id)| {
            let selected = !required.is_empty() && required.iter().all(|&i| choices[i].0);
            (selected, *id)
        })
        .collect::<Vec<_>>();
    if required.len() < 2 || result.iter().any(|&(selected, _)| selected) {
        return result;
    }

    // The same value can be obtained by different paths. For example, two
    // choices can each supply a required field, allowing the other to take its
    // default. Intersect the sets of preferred values before deduplication.
    let ops = CueNumericOps::default();
    for (i, (choices, id)) in product.iter().enumerate() {
        if !choices[required[0]].0 {
            continue;
        }
        result[i].0 = required[1..].iter().all(|&j| {
            choices[j].0
                || product.iter().any(|(other, oid)| {
                    other[j].0
                        && branches_equivalent(
                            &arena.vertex(*id).value,
                            &arena.vertex(*oid).value,
                            arena,
                            &ops,
                            Some(hir),
                        )
                })
        });
    }
    result
}
