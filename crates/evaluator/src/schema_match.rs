//! Schema validators use the live evaluation graph to test independent unifications.
use std::sync::Arc;

use rscue_core::{
    BottomKind, CueInt, CueNumericOps, Interner, Span, ValidatorConstraint, ValidatorError,
    ValueView,
};
use rscue_hir::UniverseSymbol;
use rscue_parser::FieldConstraint;
use rustc_hash::FxHashSet;

use crate::error::BottomPayload;
use crate::graph::{EvalArena, VertexId, VertexValue};
use crate::lattice::{extract_deepest_hard_bottom, vertex_values_structurally_equal};
use crate::traits::UnifyHelper;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    Count {
        expected: VertexId,
        schemas: VertexId,
    },
    If {
        condition: VertexId,
        then_schema: VertexId,
        else_schema: VertexId,
    },
}

#[derive(Debug)]
pub(crate) struct SchemaValidator {
    description: Box<str>,
    rule: Rule,
    origin: Span,
}

impl ValidatorConstraint for SchemaValidator {
    fn evaluator_constraint(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn name(&self) -> &str {
        match self.rule {
            Rule::Count { .. } => "matchN",
            Rule::If { .. } => "matchIf",
        }
    }

    fn describe(&self) -> String {
        self.description.to_string()
    }

    fn validate(&self, _: &dyn ValueView) -> Result<(), ValidatorError> {
        Err(ValidatorError::incomplete(format!(
            "{} requires an evaluation context",
            self.name()
        )))
    }
}

pub(crate) fn constraint(
    symbol: UniverseSymbol,
    args: &[VertexId],
    arena: &EvalArena,
    span: Span,
    source: Option<&str>,
) -> VertexValue {
    let rule = match (symbol, args) {
        (UniverseSymbol::MatchN, &[expected, schemas]) => Rule::Count { expected, schemas },
        (UniverseSymbol::MatchIf, &[condition, then_schema, else_schema]) => Rule::If {
            condition,
            then_schema,
            else_schema,
        },
        _ => {
            let arity = if symbol == UniverseSymbol::MatchN {
                2
            } else {
                3
            };
            return VertexValue::bottom(
                BottomKind::EvalError,
                format!("{} expects {arity} arguments", symbol.canonical_name()),
                span,
            );
        }
    };
    for &arg in args {
        let value = &arena.vertex(arg).value;
        if value.is_bottom() {
            return value.clone();
        }
    }
    if let Rule::Count { schemas, .. } = rule
        && !matches!(arena.vertex(schemas).value, VertexValue::List(_))
    {
        return VertexValue::bottom(
            BottomKind::EvalError,
            "matchN expects a list of schemas",
            span,
        );
    }
    VertexValue::Validator(vec![Arc::new(SchemaValidator {
        description: source.unwrap_or(symbol.canonical_name()).into(),
        rule,
        origin: span,
    })])
}

/// Keep an incomplete composite validation on the result of this unification.
/// Its constraint is probed again when another conjunct supplies more data.
#[derive(Debug)]
pub(crate) struct PendingValidator {
    pub(crate) constraint: Arc<dyn ValidatorConstraint>,
    pub(crate) error: BottomPayload,
}

impl ValidatorConstraint for PendingValidator {
    fn evaluator_constraint(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn name(&self) -> &str {
        self.constraint.name()
    }
    fn expected_kind(&self) -> rscue_core::ValueKind {
        self.constraint.expected_kind()
    }
    fn describe(&self) -> String {
        self.constraint.describe()
    }
    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        self.constraint.validate(value)
    }
}

pub(crate) fn pending_error(value: &VertexValue) -> Option<&BottomPayload> {
    let validators = match value {
        VertexValue::List(list) => &list.validators,
        VertexValue::Struct(st) => &st.validators,
        _ => return None,
    };
    validators.iter().find_map(|v| {
        Some(
            &v.evaluator_constraint()?
                .downcast_ref::<PendingValidator>()?
                .error,
        )
    })
}

// An inline schema can be instantiated again with fresh rule and vertex IDs.
// Compare the input declarations and immediately available data. Inspecting
// descendants would both force lazy fields and observe changes caused by the
// probe itself. A recursive schema may visit distinct children of one shape.
fn same_subject(old: &VertexValue, new: &VertexValue, arena: &EvalArena) -> bool {
    let same_slot = |lhs: VertexId, rhs: VertexId| {
        if lhs == rhs {
            return true;
        }
        let (x, y) = (arena.vertex(lhs), arena.vertex(rhs));
        x.span == y.span
            && x.origin_structs == y.origin_structs
            && match (&x.value, &y.value) {
                (a, b) if a.is_concrete_scalar() || b.is_concrete_scalar() => {
                    a.is_concrete_scalar()
                        && b.is_concrete_scalar()
                        && vertex_values_structurally_equal(a, b, arena, &CueNumericOps::default())
                            == Some(true)
                }
                (VertexValue::List(a), VertexValue::List(b)) => a.elems.len() == b.elems.len(),
                _ => std::mem::discriminant(&x.value) == std::mem::discriminant(&y.value),
            }
    };
    match (old, new) {
        (VertexValue::Struct(a), VertexValue::Struct(b)) => {
            Arc::ptr_eq(a, b)
                || (!a.origin_structs.is_empty()
                    && a.origin_structs == b.origin_structs
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().all(|field| {
                        b.get_field(field.label).is_some_and(|other| {
                            field.constraint == other.constraint
                                && same_slot(field.value, other.value)
                        })
                    }))
        }
        (VertexValue::List(a), VertexValue::List(b)) => {
            Arc::ptr_eq(a, b)
                || (a.is_open == b.is_open
                    && a.open_elem == b.open_elem
                    && a.elems.len() == b.elems.len()
                    && a.elems
                        .iter()
                        .zip(&b.elems)
                        .all(|(&lhs, &rhs)| same_slot(lhs, rhs)))
        }
        (x, y) if x.is_concrete_scalar() && y.is_concrete_scalar() => {
            vertex_values_structurally_equal(x, y, arena, &CueNumericOps::default()) == Some(true)
        }
        _ => false,
    }
}

impl SchemaValidator {
    pub(crate) fn check(
        &self,
        value: &VertexValue,
        span: Span,
        ctx: &mut dyn UnifyHelper,
    ) -> Result<(), ValidatorError> {
        let arena = ctx.arena();
        let mut repeating = false;
        for &(rule, origin, subject) in &arena.active_matches {
            if rule != self.rule && (self.origin == Span::dummy() || origin != self.origin) {
                continue;
            }
            let old = &arena.vertex(subject).value;
            if same_subject(old, value, arena) {
                // For matchN, one nested evaluation can still make progress
                // through non-recursive alternatives. A second re-entry on
                // the same subject cannot establish a match by itself.
                if repeating || matches!(rule, Rule::If { .. }) {
                    return Err(ValidatorError::new(
                        BottomKind::StructuralCycle,
                        format!("structural cycle in {}", self.name()),
                    ));
                }
                repeating = true;
            }
        }
        // The predicate and both alternatives must see the original subject.
        // A successful probe must never add fields or defaults to the output.
        let mut data = value.clone();
        match &mut data {
            VertexValue::Struct(s) if !s.validators.is_empty() => {
                Arc::make_mut(s).validators.clear()
            }
            VertexValue::List(l) if !l.validators.is_empty() => Arc::make_mut(l).validators.clear(),
            _ => {}
        }
        let subject = ctx.arena_mut().alloc_val(data, span);
        ctx.arena_mut()
            .active_matches
            .push((self.rule, self.origin, subject));
        let result = self.probe(subject, span, ctx);
        ctx.arena_mut().active_matches.pop();
        result
    }

    fn probe(
        &self,
        subject: VertexId,
        span: Span,
        ctx: &mut dyn UnifyHelper,
    ) -> Result<(), ValidatorError> {
        match self.rule {
            Rule::If {
                condition,
                then_schema,
                else_schema,
            } => {
                let selected = if compatible(subject, condition, span, ctx).is_ok() {
                    then_schema
                } else {
                    else_schema
                };
                compatible(subject, selected, span, ctx).map_err(|reason| {
                    ValidatorError::new(
                        reason.kind,
                        format!("does not satisfy {}: {}", self.description, reason.message),
                    )
                })
            }
            Rule::Count { expected, schemas } => {
                let VertexValue::List(list) = &ctx.arena().vertex(schemas).value else {
                    return Err(ValidatorError::incomplete(
                        "matchN expects a list of schemas",
                    ));
                };
                let list = Arc::clone(list);
                let (mut matched, mut incomplete) = (0, 0);
                for &schema in &list.elems {
                    match compatible(subject, schema, span, ctx) {
                        Ok(()) => matched += 1,
                        Err(e) if e.kind.is_incomplete() => incomplete += 1,
                        Err(_) => {}
                    }
                }
                let mut accepts = |n: u64| {
                    let actual = ctx
                        .arena_mut()
                        .alloc_val(VertexValue::int(CueInt::from(n)), span);
                    compatible(actual, expected, span, ctx).is_ok()
                };
                if accepts(matched) {
                    return Ok(());
                }
                let kind = if (matched + 1..=matched + incomplete).any(accepts) {
                    BottomKind::Incomplete
                } else {
                    BottomKind::Conflict
                };
                Err(ValidatorError::new(
                    kind,
                    format!("does not satisfy {}: {matched} matched", self.description),
                ))
            }
        }
    }
}

fn compatible(
    value: VertexId,
    schema: VertexId,
    span: Span,
    ctx: &mut dyn UnifyHelper,
) -> Result<(), ValidatorError> {
    let result = ctx.unify_vertices(value, schema, span);
    ctx.eval_vertex_id(result);
    ctx.materialize_for_disjunction_check(result);
    let arena = ctx.arena();
    let val = &arena.vertex(result).value;
    if let VertexValue::Bottom(b) = val {
        return Err(ValidatorError::new(b.kind, b.description()));
    }
    if let Some((_, b)) = extract_deepest_hard_bottom(val, arena, Some(ctx.interner())) {
        return Err(ValidatorError::new(b.kind, b.description()));
    }
    if let Some(b) = pending_error(val) {
        return Err(ValidatorError::new(b.kind, b.description()));
    }
    if let Some(label) = missing_required(val, arena, &mut FxHashSet::default()) {
        return Err(ValidatorError::incomplete(format!(
            "{}: field is required but not present",
            ctx.interner().resolve(label)
        )));
    }
    Ok(())
}

fn missing_required(
    val: &VertexValue,
    arena: &EvalArena,
    seen: &mut FxHashSet<VertexId>,
) -> Option<rscue_core::LabelId> {
    let mut child = |id| {
        if seen.insert(id) {
            missing_required(&arena.vertex(id).value, arena, seen)
        } else {
            None
        }
    };
    match val {
        VertexValue::Struct(st) => {
            st.fields
                .iter()
                .filter(|f| f.label.is_regular())
                .find_map(|f| match f.constraint {
                    FieldConstraint::Optional => None,
                    FieldConstraint::Required => Some(f.label),
                    _ => child(f.value),
                })
        }
        VertexValue::List(list) => list.elems.iter().copied().find_map(child),
        _ => None,
    }
}
