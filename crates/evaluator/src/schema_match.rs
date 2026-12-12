//! Schema validators use the live evaluation graph to test independent unifications.
use std::sync::Arc;

use rscue_core::{
    BottomKind, CueInt, CueNumericOps, Span, ValidatorConstraint, ValidatorError, ValueView,
};
use rscue_hir::UniverseSymbol;
use rscue_parser::FieldConstraint;
use rustc_hash::FxHashSet;

use crate::graph::{EvalArena, VertexId, VertexValue};
use crate::lattice::{extract_first_hard_bottom, vertex_values_structurally_equal};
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
    })])
}

impl SchemaValidator {
    pub(crate) fn check(
        &self,
        value: &VertexValue,
        span: Span,
        ctx: &mut dyn UnifyHelper,
    ) -> Result<(), ValidatorError> {
        let arena = ctx.arena();
        for &(rule, subject) in &arena.active_matches {
            if rule != self.rule {
                continue;
            }
            let old = &arena.vertex(subject).value;
            let same = match (old, value) {
                (VertexValue::Struct(a), VertexValue::Struct(b)) => Arc::ptr_eq(a, b),
                (VertexValue::List(a), VertexValue::List(b)) => Arc::ptr_eq(a, b),
                _ => {
                    vertex_values_structurally_equal(old, value, arena, &CueNumericOps::default())
                        == Some(true)
                }
            };
            if same {
                return match rule {
                    Rule::Count { .. } => Ok(()),
                    Rule::If { .. } => Err(ValidatorError::new(
                        BottomKind::StructuralCycle,
                        "structural cycle in matchIf",
                    )),
                };
            }
        }
        // The predicate and both alternatives must see the original subject.
        // A successful probe must never add fields or defaults to the output.
        let subject = ctx.arena_mut().alloc_val(value.clone(), span);
        ctx.arena_mut().active_matches.push((self.rule, subject));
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
                    ValidatorError::conflict(format!(
                        "does not satisfy {}: {reason}",
                        self.description
                    ))
                })
            }
            Rule::Count { expected, schemas } => {
                let VertexValue::List(list) = &ctx.arena().vertex(schemas).value else {
                    return Err(ValidatorError::incomplete(
                        "matchN expects a list of schemas",
                    ));
                };
                let list = Arc::clone(list);
                let matched = list
                    .elems
                    .iter()
                    .filter(|&&schema| compatible(subject, schema, span, ctx).is_ok())
                    .count();
                let actual = ctx
                    .arena_mut()
                    .alloc_val(VertexValue::int(CueInt::from(matched as u64)), span);
                compatible(actual, expected, span, ctx).map_err(|_| {
                    ValidatorError::conflict(format!(
                        "does not satisfy {}: {matched} matched",
                        self.description
                    ))
                })
            }
        }
    }
}

fn compatible(
    value: VertexId,
    schema: VertexId,
    span: Span,
    ctx: &mut dyn UnifyHelper,
) -> Result<(), String> {
    let result = ctx.unify_vertices(value, schema, span);
    ctx.eval_vertex_id(result);
    ctx.materialize_for_disjunction_check(result);
    let arena = ctx.arena();
    let val = &arena.vertex(result).value;
    if let VertexValue::Bottom(b) = val {
        return Err(b.message.clone());
    }
    if let Some(b) = extract_first_hard_bottom(val, arena) {
        return Err(b.message);
    }
    if has_required(val, arena, &mut FxHashSet::default()) {
        return Err("required field not present".to_owned());
    }
    Ok(())
}

fn has_required(val: &VertexValue, arena: &EvalArena, seen: &mut FxHashSet<VertexId>) -> bool {
    let mut child = |id| seen.insert(id) && has_required(&arena.vertex(id).value, arena, seen);
    match val {
        VertexValue::Struct(st) => st.fields.iter().any(|f| match f.constraint {
            FieldConstraint::Optional => false,
            FieldConstraint::Required => true,
            _ => child(f.value),
        }),
        VertexValue::List(list) => list.elems.iter().copied().any(child),
        _ => false,
    }
}
