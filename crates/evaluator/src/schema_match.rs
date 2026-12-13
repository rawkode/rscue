//! Schema validators use the live evaluation graph to test independent unifications.
mod data;

use std::sync::Arc;

use rscue_core::{
    BottomKind, CueInt, CueNumericOps, Interner, Span, ValidatorConstraint, ValidatorError,
    ValueView,
};
use rscue_hir::UniverseSymbol;
use rscue_parser::FieldConstraint;
use rustc_hash::FxHashSet;

use crate::error::BottomPayload;
use crate::graph::{ConjunctSource, EvalArena, VertexId, VertexValue};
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

#[derive(Debug, Clone)]
pub(crate) struct ActiveMatch {
    rule: Rule,
    origin: Span,
    subject: VertexId,
    original: Option<Arc<crate::graph::StructData>>,
    dependency: Dependency,
}

#[derive(Debug, Clone, Copy, Default)]
enum Dependency {
    #[default]
    Independent,
    Missing,
    Recursive,
}

/// A child that reads its own parent during a probe has to satisfy the
/// parent's original data, even before we know whether the validator holds.
/// Using the stripped subject lets the normal lattice rule out a definite
/// conflict (e.g. a scalar child vs a struct). If that test passes it still
/// cannot count as independent evidence for the result of the same check.
pub(crate) fn recursive_input(
    arena: &mut EvalArena,
    target: VertexId,
    reader: VertexId,
) -> Option<VertexId> {
    let subject = arena.active_matches.last()?.subject;
    let current = arena.vertex(target);
    if !current
        .conjuncts
        .iter()
        .any(|c| matches!(c.source, ConjunctSource::Vertex(v) if v == subject))
    {
        return None;
    }
    let VertexValue::Struct(probe) = &current.value else {
        return None;
    };
    let data = arena.active_matches.last()?.original.as_ref()?;
    let field = probe.fields.iter().find(|f| f.value == reader)?;
    let Some(input) = data.get_field(field.label) else {
        // A schema can provide a new field. There is no input on this
        // edge that depends on validating the same data again.
        return Some(target);
    };
    let supplied = input.constraint == FieldConstraint::None;
    let active = arena.active_matches.last_mut()?;
    if !supplied {
        if matches!(active.dependency, Dependency::Independent) {
            active.dependency = Dependency::Missing;
        }
        return Some(target);
    }
    active.dependency = Dependency::Recursive;
    Some(subject)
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
        for &ActiveMatch {
            rule,
            origin,
            subject,
            ..
        } in &arena.active_matches
        {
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
        let data = data::project(value, ctx);
        let original = match value {
            VertexValue::Struct(s) => Some(Arc::clone(s)),
            _ => None,
        };
        let subject = ctx.arena_mut().alloc_val(data, span);
        ctx.arena_mut().active_matches.push(ActiveMatch {
            rule: self.rule,
            origin: self.origin,
            subject,
            original,
            dependency: Dependency::Independent,
        });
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
                let selected = if check_branch(subject, condition, span, ctx).0.is_ok() {
                    then_schema
                } else {
                    else_schema
                };
                check_branch(subject, selected, span, ctx)
                    .0
                    .map_err(|reason| {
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
                let (mut matched, mut incomplete, mut cyclic) = (0, 0, 0);
                for &schema in &list.elems {
                    match check_branch(subject, schema, span, ctx) {
                        (Ok(()), _) => matched += 1,
                        (Err(e), _) if e.kind.is_incomplete() => incomplete += 1,
                        (Err(_), Dependency::Recursive) => cyclic += 1,
                        _ => {}
                    }
                }
                let mut accepts = |n: u64| {
                    let actual = ctx
                        .arena_mut()
                        .alloc_val(VertexValue::int(CueInt::from(n)), span);
                    compatible(actual, expected, span, ctx).is_ok()
                };
                if accepts(matched) {
                    // Do not prove a negative count by using the failure of
                    // the very check whose result we are deciding.
                    if (matched + 1..=matched + cyclic).any(|n| !accepts(n)) {
                        return Err(ValidatorError::new(
                            BottomKind::StructuralCycle,
                            format!("does not satisfy {}: structural cycle", self.description),
                        ));
                    }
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

fn check_branch(
    subject: VertexId,
    schema: VertexId,
    span: Span,
    ctx: &mut dyn UnifyHelper,
) -> (Result<(), ValidatorError>, Dependency) {
    let result = compatible(subject, schema, span, ctx);
    let frame = ctx
        .arena_mut()
        .active_matches
        .last_mut()
        .expect("active validator");
    let dependency = std::mem::take(&mut frame.dependency);
    match (dependency, &result) {
        (Dependency::Missing, _) => (
            Err(ValidatorError::incomplete("missing recursive field")),
            dependency,
        ),
        (Dependency::Recursive, Ok(())) => (
            Err(ValidatorError::new(
                BottomKind::StructuralCycle,
                "structural cycle",
            )),
            dependency,
        ),
        _ => (result, Dependency::Independent),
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
