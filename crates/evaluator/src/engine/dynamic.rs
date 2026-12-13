//! Evaluate each dynamic label in its own lexical scope. An iteration can add
//! several labels, so consume new entries incrementally. Only the outer
//! expansion loop revisits keys that depend on fields supplied by a later pass.

use super::*;
use crate::lattice::{is_incomplete_value, kind_label};

#[derive(Default)]
pub(super) struct PendingKeys {
    next: usize,
    retry: Vec<usize>,
    pub(super) cycle: Option<BottomPayload>,
    pub(super) reason: Option<BottomPayload>,
}

impl PendingKeys {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve<R, B, C, CD, DR>(
        &mut self,
        target: VertexId,
        siblings: &[PendingComp],
        parents: &[Option<usize>],
        state: &mut EngineState<'_, R>,
        unifier: &dyn Unifier,
        bound_checker: &B,
        closedness: &C,
        cycle_detector: &mut CD,
        default_resolver: &DR,
    ) -> Result<bool, BottomPayload>
    where
        R: StdlibRegistry,
        B: BoundChecker,
        C: ClosednessPolicy,
        CD: CycleDetector,
        DR: DefaultResolver,
    {
        let VertexValue::Struct(st) = &state.arena.vertex(target).value else {
            return Ok(false);
        };
        let end = st.dynamic_fields.len();
        let start = std::mem::replace(&mut self.next, end);
        self.reason = None;
        self.cycle = None;
        let retry = std::mem::take(&mut self.retry);
        let indices = retry.iter().copied().chain(start..end);
        let blocked = comprehension_order::blocked_keys(
            siblings,
            target,
            &state.arena,
            state.hir,
            indices.clone(),
        );
        let mut progress = false;
        for i in indices {
            let VertexValue::Struct(st) = &state.arena.vertex(target).value else {
                break;
            };
            let field = st.dynamic_fields[i].clone();
            if blocked.contains(&i) {
                self.retry.push(i);
                self.reason.get_or_insert_with(|| {
                    BottomPayload::new(
                        BottomKind::Incomplete,
                        "key value of dynamic field must be concrete",
                        state.hir.expr(field.key_expr).span(),
                    )
                });
                continue;
            }
            let key = eval_expr_with_policies(
                field.key_expr,
                field.env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let span = state.hir.expr(field.key_expr).span();
            let value = unwrap_operand(&state.arena.vertex(key).value, &state.arena);
            let error = match value {
                VertexValue::String {
                    concrete: Some(label),
                    ..
                } => {
                    // Go v0.18 misses a selector that reads a sibling key
                    // already installed in this pass. A later pass (e.g.
                    // reversed declarations) sees the complete field set.
                    if state.go_cue_018_compat
                        && i >= start
                        && matches!(state.hir.expr(field.key_expr), HirExpr::Selector { .. })
                        && let VertexValue::Struct(data) = &state.arena.vertex(target).value
                        && data.dynamic_fields[start..i]
                            .iter()
                            .any(|d| d.resolved_vertex == Some(key))
                    {
                        continue;
                    }
                    install_resolved_dynamic_field(target, i, label.clone(), field, parents, state);
                    progress = true;
                    continue;
                }
                // A lookup through the enclosing struct can appear cyclic
                // before a second computed label has been installed.
                VertexValue::Bottom(b) if b.kind == BottomKind::Cycle => {
                    self.cycle.get_or_insert_with(|| b.clone());
                    self.retry.push(i);
                    continue;
                }
                VertexValue::Bottom(b) if b.is_hard_error() => return Err(b.clone()),
                VertexValue::Bottom(b) => b.clone(),
                v if is_incomplete_value(v) => BottomPayload::new(
                    BottomKind::Incomplete,
                    "key value of dynamic field must be concrete",
                    span,
                ),
                VertexValue::Int { .. } => {
                    return Err(BottomPayload::new(
                        BottomKind::EvalError,
                        "integer fields not supported",
                        span,
                    ));
                }
                other => {
                    let key = state
                        .sources
                        .and_then(|map| map.dyn_slice(span))
                        .unwrap_or("value");
                    return Err(BottomPayload::new(
                        BottomKind::EvalError,
                        format!("invalid index {key} (invalid type {})", kind_label(other)),
                        span,
                    ));
                }
            };
            self.retry.push(i);
            self.reason.get_or_insert(error);
        }
        Ok(progress)
    }
}

/// A guard nested in a loop can finish in a later pass. Group the labels
/// it contributes with that iteration, without changing the traversal order
/// seen by expressions that iterate over the struct.
pub(super) fn record_chains(
    st: &mut StructData,
    target: VertexId,
    arena: &EvalArena,
    hir: &mut HirArena,
) {
    if st.dynamic_fields.is_empty() {
        return;
    }
    type OrderedField = (SmallVec<[u32; 2]>, usize, LabelId);
    let mut by_span = FxHashMap::default();
    let mut chains: Vec<(Span, bool, Vec<OrderedField>)> = Vec::new();
    for field in &st.dynamic_fields {
        let Some(key) = field.resolved_key.as_deref() else {
            continue;
        };
        // This regular label was already interned when its field was installed.
        let label = hir
            .interner_mut()
            .intern_label(key, LabelKind::Regular, None);
        let position = match &st.field_index {
            Some(index) => index.get(&label).copied(),
            None => st.fields.iter().position(|slot| slot.label == label),
        };
        let Some(position) = position else { continue };
        let mut path = SmallVec::new();
        if let Some(root) = field.comp_root_span {
            // Each yielded struct gets its own frame. Frame IDs increase in
            // iteration order, even when the fields themselves arrive in batches.
            let mut env = Some(field.env);
            while let Some(id) = env {
                let frame = arena.env(id);
                if let Some(sid) = frame.hir_struct {
                    let span = hir.hir_struct(sid).span;
                    if frame.vertex != Some(target)
                        || span.file != root.file
                        || !root.contains_offset(span.start)
                    {
                        break;
                    }
                    path.push(id.raw());
                }
                env = frame.parent;
            }
            path.reverse();
        }
        let root = field.comp_root_span.unwrap_or(field.span);
        let is_for = field.comp_root_span.is_some();
        let index = *by_span
            .entry((root.file, root.start, is_for))
            .or_insert_with(|| {
                chains.push((root, is_for, Vec::new()));
                chains.len() - 1
            });
        chains[index].2.push((path, position, label));
    }
    for (root, is_for, mut items) in chains {
        if !items.is_sorted() {
            items.sort_unstable();
        }
        // Topological sorting already skips duplicate labels in a chain.
        let labels = items.into_iter().map(|(_, _, label)| label).collect();
        st.field_chains.push(crate::graph::FieldChain {
            file: root.file,
            pos: root.start,
            is_explicit: false,
            is_comp: false,
            is_for,
            labels,
        });
    }
}
