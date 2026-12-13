//! Apply encoded input to the live schema. A snapshot of a definition
//! loses optional fields that have not been forced, computed patterns,
//! and lexical references between fields.
use super::*;
use crate::lattice::{diagnostic_rhs, diagnostic_value, unwrap_operand};
use rscue_core::{MaterializedValue, ValidatorConstraint, ValidatorError, ValueView};
use rustc_hash::FxHashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Json,
    Yaml,
    PartialYaml,
}

impl Mode {
    pub(crate) fn for_builtin(name: &str) -> Option<Self> {
        match name {
            "encoding/json.Validate" => Some(Self::Json),
            "encoding/yaml.Validate" => Some(Self::Yaml),
            "encoding/yaml.ValidatePartial" => Some(Self::PartialYaml),
            _ => None,
        }
    }

    fn decode(self, bytes: &[u8]) -> Result<Vec<MaterializedValue>, ValidatorError> {
        match self {
            Self::Json => rscue_stdlib::json_fmt::unmarshal_json(bytes)
                .map(|doc| vec![doc])
                .map_err(|_| ValidatorError::conflict("json: invalid JSON")),
            Self::Yaml | Self::PartialYaml => rscue_stdlib::yaml::parse_yaml_for_merge(bytes),
        }
    }
}

#[derive(Debug)]
pub(crate) struct DocumentValidator {
    mode: Mode,
    schema: VertexId,
    origin: Span,
    description: Option<Box<str>>,
}

impl ValidatorConstraint for DocumentValidator {
    fn evaluator_constraint(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn name(&self) -> &str {
        match self.mode {
            Mode::Json => "encoding/json.Validate",
            Mode::Yaml => "encoding/yaml.Validate",
            Mode::PartialYaml => "encoding/yaml.ValidatePartial",
        }
    }

    fn describe(&self) -> String {
        self.description
            .as_deref()
            .unwrap_or_else(|| self.name())
            .to_owned()
    }

    fn validate(&self, _: &dyn ValueView) -> Result<(), ValidatorError> {
        Err(ValidatorError::incomplete(format!(
            "{} requires an evaluation context",
            self.name()
        )))
    }
}

impl DocumentValidator {
    pub(crate) fn check(
        &self,
        input: &VertexValue,
        span: Span,
        ctx: &mut dyn UnifyHelper,
        direct: bool,
    ) -> Result<(), BottomPayload> {
        // A guard on the schema argument belongs to its lexical scope.
        // Input data cannot decide it. Let the caller retry once the
        // dependencies are concrete instead of checking a partial schema.
        if let VertexValue::Struct(st) = &ctx.arena().vertex(self.schema).value
            && let Some(error) = st.pending_error()
        {
            return Err(error);
        }
        let input_span = |ctx: &dyn UnifyHelper| {
            if direct {
                self.origin
            } else {
                ctx.operand_span(input, None).unwrap_or(span)
            }
        };
        let docs = {
            let bytes = match unwrap_operand(input, ctx.arena()) {
                VertexValue::String {
                    concrete: Some(s), ..
                } => s.as_bytes(),
                VertexValue::Bytes {
                    concrete: Some(s), ..
                } => s.as_slice(),
                VertexValue::Bottom(b) => return Err(b.clone()),
                v if crate::lattice::is_incomplete_value(v) => {
                    return Err(BottomPayload::new(
                        BottomKind::Incomplete,
                        format!("non-concrete argument to {}", self.name()),
                        self.origin,
                    ));
                }
                _ => {
                    return Err(BottomPayload::new(
                        BottomKind::Conflict,
                        format!("{} expects string or bytes", self.name()),
                        self.origin,
                    ));
                }
            };
            self.mode.decode(bytes).map_err(|e| {
                self.failure(
                    input,
                    direct,
                    input_span(ctx),
                    BottomPayload::new(e.kind, e.message, self.origin),
                )
            })?
        };
        for doc in docs {
            let Some(result) = ctx.unify_document(self.schema, doc, self.origin) else {
                return Err(BottomPayload::new(
                    BottomKind::EvalError,
                    "cannot import validation input",
                    self.origin,
                ));
            };
            let mut reasons = document_errors(result, self.mode, ctx);
            if reasons.is_empty() {
                continue;
            }
            // A hard conflict takes precedence over a pending required
            // field, regardless of declaration order.
            reasons.sort_by_key(|b| b.kind.is_incomplete());
            let loc = input_span(ctx);
            let mut errors = reasons
                .into_iter()
                .map(|reason| self.failure(input, direct, loc, reason));
            if let Some(mut first) = errors.next() {
                if errors.len() > 0 {
                    let causes = std::iter::once(first.to_bottom_data())
                        .chain(errors.map(|e| e.to_bottom_data()))
                        .collect();
                    first.with_causes(false, causes);
                }
                return Err(first);
            }
        }
        Ok(())
    }

    fn failure(
        &self,
        input: &VertexValue,
        direct: bool,
        span: Span,
        reason: BottomPayload,
    ) -> BottomPayload {
        let name = self.name();
        let message = if direct {
            format!("error in call to {name}: {}", reason.message)
        } else {
            format!(
                "invalid value {} (does not satisfy {name}): {}",
                diagnostic_value(input),
                reason.message
            )
        };
        // Strict YAML promises a concrete instance, including the
        // outcome of any nested validators on a decoded value.
        let kind = if self.mode == Mode::Yaml || reason.is_hard_error() {
            BottomKind::Conflict
        } else {
            BottomKind::Incomplete
        };
        let mut err = BottomPayload::new(kind, message, self.origin);
        for loc in std::iter::once(reason.span)
            .chain(reason.related().iter().copied())
            .chain((!direct).then_some(span))
        {
            if !loc.is_dummy() && loc != self.origin && !err.related().contains(&loc) {
                err.context_mut().related.push(loc);
            }
        }
        err
    }
}

// JSON validation checks for missing required fields (CUE Final).
// YAML validation additionally requires a concrete result. A default
// or an explicit value supplied by the schema may complete a field.
fn document_errors(root: VertexId, mode: Mode, ctx: &dyn UnifyHelper) -> Vec<BottomPayload> {
    let concrete = mode == Mode::Yaml;
    let arena = ctx.arena();
    let mut errors = Vec::new();
    let mut work = vec![root];
    let mut seen = FxHashSet::default();
    while let Some(id) = work.pop() {
        if !seen.insert(id) {
            continue;
        }
        let v = arena.vertex(id);
        if let Some(reason) = crate::schema_match::pending_error(&v.value)
            && concrete
        {
            errors.push(reason.clone());
        }
        let value = unwrap_operand(&v.value, arena);
        match value {
            VertexValue::Struct(st) => {
                if concrete && let Some(error) = st.pending_error() {
                    errors.push(error);
                }
                for field in st.fields.iter().rev().filter(|f| f.label.is_regular()) {
                    match field.constraint {
                        FieldConstraint::Required if mode != Mode::PartialYaml => {
                            let kind = if concrete {
                                BottomKind::Conflict
                            } else {
                                BottomKind::Incomplete
                            };
                            errors.push(BottomPayload::new(
                                kind,
                                "field is required but not present",
                                arena.vertex(field.value).span,
                            ));
                        }
                        FieldConstraint::None => work.push(field.value),
                        _ => {}
                    }
                }
            }
            VertexValue::List(list) => work.extend(list.elems.iter().rev().copied()),
            VertexValue::Bottom(b) if b.is_hard_error() || concrete => errors.push(b.clone()),
            _ if !concrete || value.is_concrete_scalar() => {}
            _ => {
                let span = ctx.operand_span(value, Some(id)).unwrap_or(v.span);
                errors.push(incomplete(value, span, arena));
            }
        }
    }
    errors
}

#[cold]
fn incomplete(value: &VertexValue, span: Span, arena: &EvalArena) -> BottomPayload {
    let (description, origin) = match value {
        VertexValue::Bound(b) if let [constraint] = b.constraints.as_slice() => (
            format!(
                "{}{}",
                constraint.op,
                diagnostic_rhs(&constraint.rhs, arena)
            ),
            constraint.span,
        ),
        VertexValue::Disjunction(d) => (
            d.variants
                .iter()
                .map(|v| diagnostic_value(&arena.vertex(v.vertex).value))
                .collect::<Vec<_>>()
                .join(" | "),
            span,
        ),
        _ => (diagnostic_value(value), span),
    };
    BottomPayload::new(
        BottomKind::Conflict,
        format!("incomplete value {description}"),
        origin,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply<R, B, C, CD, DR>(
    mode: Mode,
    args: &[VertexId],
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
    let schema = *args.last().expect("validator has a schema argument");
    if state.arena.vertex(schema).value.is_bottom() {
        return schema;
    }
    let validator = DocumentValidator {
        mode,
        schema,
        origin: span,
        description: state
            .sources
            .and_then(|s| s.dyn_slice(span))
            .map(Into::into),
    };
    let [input, _] = args else {
        return state
            .arena
            .alloc_val(VertexValue::Validator(vec![Arc::new(validator)]), span);
    };
    let value = state.arena.vertex(*input).value.clone();
    let mut bridge = EngineUnifyBridge {
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    };
    let result = match validator.check(&value, span, &mut bridge, true) {
        Ok(()) => VertexValue::Bool(Some(true)),
        Err(err) => VertexValue::Bottom(err),
    };
    state.arena.alloc_val(result, span)
}
