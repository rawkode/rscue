//! Track field sets observed during iteration and length checks.

use std::sync::Arc;

use rscue_core::{BottomKind, LabelId, Span};
use rscue_hir::{HirExpr, HirExprId};

use super::{
    BottomPayload, EngineState, EnvId, EvalState, FieldConstraint, SlotSource, StructData,
    VertexId, VertexValue,
};

// A later comprehension can reopen a previously evaluated field. Keep its
// original field set until expansion is complete. Only retain an Arc when
// the receiver or its parent can still acquire new conjuncts.
pub(super) struct Observation {
    fields: Arc<StructData>,
    source: Read,
    span: Span,
}

#[derive(Clone, Copy)]
enum Read {
    Iteration,
    Length,
    ElementLength,
}

impl<R> EngineState<'_, R> {
    fn may_grow(&self, subject: VertexId) -> bool {
        let v = self.arena.vertex(subject);
        v.state == EvalState::StructExpanding
            || v.conjuncts.iter().any(|c| {
                self.arena
                    .env(c.env)
                    .vertex
                    .is_some_and(|p| self.arena.vertex(p).state == EvalState::StructExpanding)
            })
    }

    pub(crate) fn observe_iteration(
        &mut self,
        subject: VertexId,
        fields: &Arc<StructData>,
        span: Span,
    ) {
        if self.may_grow(subject) {
            self.observed_fields
                .entry(subject)
                .or_insert_with(|| Observation {
                    fields: Arc::clone(fields),
                    source: Read::Iteration,
                    span,
                });
        }
    }

    pub(crate) fn observe_length(
        &mut self,
        subject: VertexId,
        env: EnvId,
        span: Span,
    ) -> Option<BottomPayload> {
        let VertexValue::Struct(fields) = &self.arena.vertex(subject).value else {
            return None;
        };
        if let Some(reason) = fields.pending_error() {
            return Some(reason);
        }
        if !self.may_grow(subject) {
            return None;
        }
        // References to a length cannot decide whether a new static label
        // exists on that same struct. This includes guards which happened
        // to be false before the conditional label became known.
        if let Some((target, body)) = self.comprehension_output
            && let Some(label) = self.missing_label(body, target, subject)
        {
            return Some(BottomPayload::new(
                BottomKind::Incomplete,
                format!("cyclic reference to field {}", self.hir.label(label)),
                span,
            ));
        }
        let mut current = Some(env);
        let mut source = Read::Length;
        while let Some(e) = current {
            let frame = self.arena.env(e);
            if frame
                .lets
                .iter()
                .any(|(_, s)| matches!(s, SlotSource::Vertex(v) if *v == subject))
            {
                source = Read::ElementLength;
                break;
            }
            current = frame.parent;
        }
        self.observed_fields
            .entry(subject)
            .or_insert_with(|| Observation {
                fields: Arc::clone(fields),
                source,
                span,
            });
        None
    }

    fn missing_label(
        &self,
        body: HirExprId,
        target: VertexId,
        subject: VertexId,
    ) -> Option<LabelId> {
        let HirExpr::Struct { struct_id, .. } = self.hir.expr(body) else {
            return None;
        };
        let VertexValue::Struct(st) = &self.arena.vertex(target).value else {
            return None;
        };
        for &id in self.hir.field_list(self.hir.hir_struct(*struct_id).fields) {
            let field = self.hir.field(id);
            let slot = st.get_field(field.label);
            if target == subject && field.label.is_regular() && slot.is_none() {
                return Some(field.label);
            }
            if let Some(slot) = slot {
                for c in self.hir.field_conjuncts(field.conjuncts) {
                    if let Some(label) = self.missing_label(c.value, slot.value, subject) {
                        return Some(label);
                    }
                }
            }
        }
        None
    }
}

impl Observation {
    pub(super) fn check<R>(
        &self,
        st: &Arc<StructData>,
        state: &EngineState<'_, R>,
    ) -> Option<BottomPayload> {
        if Arc::ptr_eq(st, &self.fields) {
            return None;
        }
        for field in &st.fields {
            if !field.label.is_regular()
                || field.constraint != FieldConstraint::None
                || self
                    .fields
                    .get_field(field.label)
                    .is_some_and(|before| before.constraint == FieldConstraint::None)
            {
                continue;
            }
            // Statically declared fields are known before the iterator runs.
            // A late dynamic key adds a genuinely new field to the domain.
            let dynamic = st
                .dynamic_fields
                .iter()
                .any(|df| df.resolved_vertex == Some(field.value));
            let label = state.hir.label(field.label);
            let reason = match self.source {
                Read::Iteration if !dynamic => continue,
                Read::Length | Read::ElementLength
                    if !dynamic
                        && (matches!(self.source, Read::Length)
                            || self.fields.get_field(field.label).is_some()) =>
                {
                    return Some(BottomPayload::new(
                        BottomKind::Cycle,
                        format!("cyclic reference to field {label}"),
                        self.span,
                    ));
                }
                Read::Iteration => "iterated over by comprehension",
                Read::Length | Read::ElementLength => "referenced",
            };
            return Some(BottomPayload::new(
                BottomKind::EvalError,
                format!("adding field {label} not allowed as field set was already {reason}"),
                state.arena.vertex(field.value).span,
            ));
        }
        None
    }
}
