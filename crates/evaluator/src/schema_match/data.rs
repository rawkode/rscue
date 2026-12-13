//! Data seen by a validator. A probe must not inherit closedness, optional
//! and required constraints, or sibling validators from the subject.
//! Preserve the original graph and share unmodified subtrees between probes.

use std::sync::Arc;

use rscue_parser::FieldConstraint;
use rustc_hash::FxHashMap;

use crate::engine::with_eval_stack;
use crate::graph::{EvalState, StructData, VertexId, VertexValue};
use crate::traits::UnifyHelper;

/// CUE tests struct fields as data. List elements unify positionally and
/// retain their own patterns, optional fields, defaults and explicit close.
/// Closure inherited from a surrounding definition is removed in both cases.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Mode {
    Data,
    Element,
}

pub(super) fn project(value: &VertexValue, ctx: &mut dyn UnifyHelper) -> VertexValue {
    let mut project = Projection {
        ctx,
        seen: FxHashMap::default(),
    };
    project
        .composite(value, Mode::Data, 0)
        .unwrap_or_else(|| value.clone())
}

struct Projection<'a> {
    ctx: &'a mut dyn UnifyHelper,
    seen: FxHashMap<(VertexId, Mode), VertexId>,
}

impl Projection<'_> {
    fn child(&mut self, id: VertexId, mode: Mode, depth: usize) -> VertexId {
        if let Some(&projected) = self.seen.get(&(id, mode)) {
            return projected;
        }
        if self.ctx.arena().vertex(id).state == EvalState::Unstarted {
            self.ctx.eval_vertex_id(id);
        }
        let v = self.ctx.arena().vertex(id);
        if v.state != EvalState::Evaluated
            || !matches!(
                &v.value,
                VertexValue::Struct(_) | VertexValue::List(_) | VertexValue::Disjunction(_)
            )
        {
            return id;
        }
        let span = v.span;
        let inherited = v
            .conjuncts
            .iter()
            .any(|c| c.close_mode.is_inherited_closed());
        let value = v.value.clone();
        self.seen.insert((id, mode), id);
        let projected = with_eval_stack(depth, || {
            if mode == Mode::Data
                && let VertexValue::Disjunction(d) = &value
                && let Some(default) = d.default_vertex
            {
                return self.child(default, mode, depth + 1);
            }
            match self.composite(&value, mode, depth) {
                Some(data) => self.ctx.arena_mut().alloc_val(data, span),
                // A retained expression could otherwise reintroduce its
                // enclosing definition's closure on the next unification.
                None if inherited => self.ctx.arena_mut().alloc_val(value, span),
                None => id,
            }
        });
        self.seen.insert((id, mode), projected);
        projected
    }

    fn composite(&mut self, value: &VertexValue, mode: Mode, depth: usize) -> Option<VertexValue> {
        match value {
            VertexValue::Struct(s) => self.structure(s, mode, depth),
            VertexValue::List(list) => {
                let mut out = list.clone();
                if !out.validators.is_empty() {
                    Arc::make_mut(&mut out).validators.clear();
                }
                for (i, &child) in list.elems.iter().enumerate() {
                    let id = self.child(child, Mode::Element, depth + 1);
                    if id != child {
                        Arc::make_mut(&mut out).elems[i] = id;
                    }
                }
                (!Arc::ptr_eq(list, &out)).then_some(VertexValue::List(out))
            }
            VertexValue::Disjunction(d) => {
                let mut out = d.clone();
                let marked = mode == Mode::Data && d.variants.iter().any(|b| b.is_default);
                for (i, branch) in d.variants.iter().enumerate() {
                    if marked && !branch.is_default {
                        continue;
                    }
                    let next = self.child(branch.vertex, mode, depth + 1);
                    if next != branch.vertex {
                        Arc::make_mut(&mut out).variants[i].vertex = next;
                    }
                }
                if marked {
                    Arc::make_mut(&mut out).variants.retain(|v| v.is_default);
                }
                (!Arc::ptr_eq(d, &out)).then_some(VertexValue::Disjunction(out))
            }
            _ => None,
        }
    }

    fn structure(&mut self, s: &Arc<StructData>, mode: Mode, depth: usize) -> Option<VertexValue> {
        let mut out = s.clone();
        if mode == Mode::Element {
            if s.closed_sets.iter().any(|cs| cs.from_enclosing_def) {
                let data = Arc::make_mut(&mut out);
                data.closed_sets.retain(|cs| !cs.from_enclosing_def);
                data.is_closed = !data.closed_sets.is_empty();
            }
        } else if s.is_closed
            || !s.closed_sets.is_empty()
            || !s.validators.is_empty()
            || !s.patterns.is_empty()
            || !s.dynamic_fields.is_empty()
        {
            let data = Arc::make_mut(&mut out);
            data.validators.clear();
            data.closed_sets.clear();
            data.patterns.clear();
            data.dynamic_fields.clear();
            data.is_closed = false;
        }
        let mut filter = false;
        for (i, field) in s.fields.iter().enumerate() {
            if !field.label.is_regular() || field.constraint != FieldConstraint::None {
                filter = mode == Mode::Data;
                continue;
            }
            let next = self.child(field.value, mode, depth + 1);
            if next != field.value {
                Arc::make_mut(&mut out).fields[i].value = next;
            }
        }
        if filter {
            let data = Arc::make_mut(&mut out);
            data.fields
                .retain(|f| f.label.is_regular() && f.constraint == FieldConstraint::None);
            data.rebuild_field_index();
            data.field_chains.clear();
            data.export_order.clear();
        }
        (!Arc::ptr_eq(&out, s)).then_some(VertexValue::Struct(out))
    }
}
