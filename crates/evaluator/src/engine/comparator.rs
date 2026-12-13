//! CUE comparators keep their lexical environment. Sort the existing element
//! vertices so comparing two records does not re-encode them or force fields
//! that the comparator never reads.
use super::*;
use crate::graph::ListData;
use crate::lattice::is_incomplete_value;
use rscue_core::{ValidatorConstraint, ValidatorError, ValueKind, ValueView};

#[derive(Debug)]
pub(crate) struct IsSorted {
    comparator: VertexId,
    x: LabelId,
    y: LabelId,
    less: LabelId,
    description: Option<Box<str>>,
}

impl ValidatorConstraint for IsSorted {
    fn evaluator_constraint(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn name(&self) -> &str {
        "list.IsSorted"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn describe(&self) -> String {
        self.description
            .as_deref()
            .unwrap_or(self.name())
            .to_string()
    }

    fn validate(&self, _: &dyn ValueView) -> Result<(), ValidatorError> {
        Err(ValidatorError::incomplete(
            "CUE comparator requires an evaluation context",
        ))
    }
}

fn error(message: &str) -> ValidatorError {
    ValidatorError::new(BottomKind::EvalError, message)
}

impl IsSorted {
    fn less(
        &self,
        x: VertexId,
        y: VertexId,
        span: Span,
        ctx: &mut dyn UnifyHelper,
    ) -> Result<bool, ValidatorError> {
        let mut pair = StructData::default();
        pair.ensure_field(self.x, FieldConstraint::None, || x);
        pair.ensure_field(self.y, FieldConstraint::None, || y);
        let args = ctx
            .arena_mut()
            .alloc_val(VertexValue::struct_val(pair), span);
        let merged = ctx.unify_vertices(self.comparator, args, span);
        let result = match &ctx.arena().vertex(merged).value {
            VertexValue::Struct(st) => {
                st.get_field(self.less)
                    .ok_or_else(|| error("field not found: less"))?
                    .value
            }
            VertexValue::Bottom(e) => return Err(ValidatorError::new(e.kind, e.message.clone())),
            _ => return Err(error("list comparator must be a struct")),
        };
        let result = ctx.eval_vertex_id(result);
        match &ctx.arena().vertex(result).value {
            VertexValue::Bool(Some(v)) => Ok(*v),
            VertexValue::Bottom(e) => Err(ValidatorError::new(e.kind, e.message.clone())),
            v if is_incomplete_value(v) => Err(ValidatorError::incomplete(
                "comparator 'less' must evaluate to concrete bool",
            )),
            _ => Err(error("comparator 'less' must evaluate to bool")),
        }
    }

    fn run(
        &self,
        input: &VertexValue,
        span: Span,
        ctx: &mut dyn UnifyHelper,
        check_only: bool,
    ) -> Result<VertexValue, ValidatorError> {
        let list = match unwrap_operand(input, ctx.arena()) {
            VertexValue::List(list) => Arc::clone(list),
            VertexValue::Bottom(e) => return Err(ValidatorError::new(e.kind, e.message.clone())),
            v if is_incomplete_value(v) => {
                return Err(ValidatorError::incomplete("expected a concrete list"));
            }
            _ => return Err(error("expected a list")),
        };
        match unwrap_operand(&ctx.arena().vertex(self.comparator).value, ctx.arena()) {
            // Even an empty list requires an actual comparator. Optional
            // and required constraints alone do not supply these fields.
            VertexValue::Struct(st) => {
                for field in [self.less, self.x, self.y] {
                    if !st
                        .get_field(field)
                        .is_some_and(|f| f.constraint == FieldConstraint::None)
                    {
                        return Err(error(&format!(
                            "field not found: {}",
                            ctx.interner().resolve(field)
                        )));
                    }
                }
            }
            VertexValue::Bottom(e) => return Err(ValidatorError::new(e.kind, e.message.clone())),
            v if is_incomplete_value(v) => {
                return Err(ValidatorError::incomplete("expected a concrete comparator"));
            }
            _ => return Err(error("list comparator must be a struct")),
        }
        if check_only {
            for pair in list.elems.windows(2) {
                if self.less(pair[1], pair[0], span, ctx)? {
                    return Ok(VertexValue::Bool(Some(false)));
                }
            }
            return Ok(VertexValue::Bool(Some(true)));
        }
        let mut elems = list.elems.clone();
        rscue_stdlib::pkg::list::try_sort_by(&mut elems, |&x, &y| self.less(x, y, span, ctx))?;
        Ok(VertexValue::list_val(ListData {
            elems,
            can_reopen: false,
            closed_by_definition: false,
            is_open: false,
            open_elem: None,
            validators: SmallVec::new(),
        }))
    }

    pub(crate) fn check(
        &self,
        val: &VertexValue,
        span: Span,
        ctx: &mut dyn UnifyHelper,
    ) -> Result<(), ValidatorError> {
        if matches!(
            self.run(val, span, ctx, true)?,
            VertexValue::Bool(Some(true))
        ) {
            Ok(())
        } else {
            Err(ValidatorError::conflict("list is not sorted"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply<R, B, C, CD, DR>(
    check_only: bool,
    list: Option<VertexId>,
    comparator: VertexId,
    span: Span,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) -> VertexId
where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    let interner = state.hir.interner_mut();
    let check = IsSorted {
        comparator,
        x: interner.intern_label("x", LabelKind::Regular, None),
        y: interner.intern_label("y", LabelKind::Regular, None),
        less: interner.intern_label("less", LabelKind::Regular, None),
        description: if list.is_none() {
            state
                .sources
                .and_then(|map| map.dyn_slice(span))
                .map(Into::into)
        } else {
            None
        },
    };
    let Some(list) = list else {
        if state.arena.vertex(comparator).value.is_bottom() {
            return comparator;
        }
        return state
            .arena
            .alloc_val(VertexValue::Validator(vec![Arc::new(check)]), span);
    };
    let input = state.arena.vertex(list).value.clone();
    let mut bridge = EngineUnifyBridge {
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    };
    let value = check
        .run(&input, span, &mut bridge, check_only)
        .unwrap_or_else(|e| VertexValue::bottom(e.kind, e.message, span));
    state.arena.alloc_val(value, span)
}
