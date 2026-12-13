//! Expression evaluation, operators, stdlib/universe calls, comprehensions,
//! and demand-driven deep materialization for `CueEvalEngine`.

mod alternatives;
mod inline;
mod siblings;
pub(crate) use inline::InlineSelection;

use std::sync::Arc;

use rscue_core::{
    BottomKind, BoundOp, CueFloat, CueInt, CueNumber, CueNumericOps, Interner, LabelId, LabelKind,
    NumericOps, Span, Spanned, parse_cue_float, parse_cue_int,
};
use rscue_hir::{
    HirArena, HirBinaryOp, HirClause, HirComprehensionId, HirExpr, HirExprId, HirInterpPart,
    HirStructId, HirUnaryOp, ResolvedRef, ScopeKind, UniverseSymbol,
};
use rscue_parser::FieldConstraint;
use rscue_stdlib::{BuiltinMode, StdlibMember, StdlibRegistry};
use smallvec::SmallVec;

use crate::engine::{
    EngineState, StructRecipe, call_unifier, compute_conjunct_key, compute_recipes_conjunct_key,
    eval_struct_recipes_with_policies, eval_vertex_with_policies, try_fast_reuse_pure_def,
    try_unwrap_vertex_recipes, unify_vertices_with_policies,
};
use crate::error::BottomPayload;
use crate::graph::{
    BoundConstraint, BoundData, BoundRhs, BuiltinTarget, CloseMode, Conjunct, ConjunctSource,
    EnvFrame, EnvId, EvalArena, EvalState, ListData, SlotSource, StructData, Vertex, VertexId,
    VertexValue,
};
use crate::lattice::{
    has_hard_bottom_recursive, is_incomplete_value, kind_label, ord_matches, unwrap_operand,
    vertex_values_structurally_equal,
};
use crate::traits::{
    BoundChecker, ClosednessPolicy, CycleDetector, DefaultResolver, Unifier,
};
use crate::value_view::{ArenaView, materialized_to_vertex_value};

pub(crate) enum CompYield {
    HirStruct {
        struct_id: HirStructId,
        env: EnvId,
        close_mode: CloseMode,
    },
    Vertex(VertexId),
}

// ============================================================================
// Expression Evaluation
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_expr_with_policies<R, B, C, CD, DR>(
    expr_id: HirExprId,
    env: EnvId,
    close_mode: CloseMode,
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
    if state.expr_depth > 1536 {
        let span = state.hir.expr(expr_id).span();
        return state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::StructuralCycle,
                "expression recursion depth exceeded",
                span,
            ),
            span,
        );
    }
    state.expr_depth += 1;
    let out = crate::engine::with_eval_stack(state.expr_depth, || {
        eval_expr_with_policies_inner(
            expr_id,
            env,
            close_mode,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        )
    });
    state.expr_depth -= 1;
    out
}

#[allow(clippy::too_many_arguments)]
fn eval_expr_with_policies_inner<R, B, C, CD, DR>(
    expr_id: HirExprId,
    env: EnvId,
    close_mode: CloseMode,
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
    let expr = state.hir.expr(expr_id).clone();
    match expr {
        HirExpr::Ref { reference, span } => eval_ref(
            reference,
            env,
            close_mode,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Unresolved { name, span } => {
            let s = state.hir.str(name);
            state.arena.alloc_val(
                VertexValue::bottom(
                    BottomKind::EvalError,
                    format!("reference '{s}' not found"),
                    span,
                ),
                span,
            )
        }
        HirExpr::Bottom(span) => state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::UserError,
                "explicit error (_|_ literal) in source",
                span,
            ),
            span,
        ),
        HirExpr::Null(span) => state.arena.alloc_val(VertexValue::Null, span),
        HirExpr::Bool { value, span } => state.arena.alloc_val(VertexValue::Bool(Some(value)), span),
        HirExpr::Int { value, span } => state.arena.alloc_val(VertexValue::int(value), span),
        HirExpr::Float { value, span } => state.arena.alloc_val(VertexValue::float(value), span),
        HirExpr::String { value, span } => {
            let s = state.hir.str(value).to_string();
            state.arena.alloc_val(VertexValue::string(s), span)
        }
        HirExpr::Bytes { value, span } => {
            let b = state.hir.bytes(value).to_vec();
            state.arena.alloc_val(VertexValue::bytes(b), span)
        }
        HirExpr::Interpolate {
            is_bytes,
            parts,
            span,
        } => eval_interpolate(
            is_bytes,
            parts,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::List {
            elems,
            ellipsis,
            open_by_default,
            span,
            ..
        } => eval_list(
            elems,
            ellipsis,
            open_by_default,
            env,
            close_mode,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Struct { struct_id, span } => {
            let vid = state.arena.alloc_conjunct(Conjunct {
                env,
                source: ConjunctSource::Struct(struct_id),
                close_mode,
                span,
                caller_env: None,
            });
            eval_struct_recipes_with_policies(
                vid,
                &[StructRecipe::new(struct_id, env, close_mode, span)],
                &[],
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            vid
        }
        HirExpr::Comprehension { comp_id, span } => {
            match expand_comprehension_with_policies(
                comp_id,
                env,
                close_mode,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            ) {
                Ok(yields) => {
                    if yields.is_empty() {
                        state
                            .arena
                            .alloc_val(VertexValue::struct_val(StructData::default()), span)
                    } else if yields.len() == 1 {
                        yields[0]
                    } else {
                        let mut acc = yields[0];
                        for &yv in &yields[1..] {
                            acc = unify_vertices_with_policies(
                                acc,
                                yv,
                                span,
                                state,
                                unifier,
                                bound_checker,
                                closedness,
                                cycle_detector,
                                default_resolver,
                            );
                        }
                        acc
                    }
                }
                Err(b) => state.arena.alloc_val(VertexValue::Bottom(b), span),
            }
        }
        HirExpr::Selector { base, label, span } => {
            let base_vid = if let HirExpr::Ref {
                reference: ResolvedRef::Import { import_id },
                span,
            } = *state.hir.expr(base)
            {
                // Keep direct import selectors on the package lookup path for
                // lazy field access and closed-definition caching.
                let package = eval_import(import_id, env, span, state);
                state.arena.alloc_val(package, span)
            } else {
                eval_expr_with_policies(
                    base,
                    env,
                    CloseMode::Open,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                )
            };
            let inline = match InlineSelection::check(
                expr_id,
                base,
                base_vid,
                env,
                cycle_detector.current_vertex(),
                state,
            ) {
                Ok(Some(selection)) => {
                    state.inline_selections.push(selection);
                    true
                }
                Ok(None) => false,
                Err(kind) => {
                    let message = if kind == BottomKind::Cycle {
                        "reference cycle detected"
                    } else {
                        "structural cycle"
                    };
                    return state
                        .arena
                        .alloc_val(VertexValue::bottom(kind, message, span), span);
                }
            };
            let res = eval_struct_field_lookup(
                base_vid,
                label,
                true,
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if inline {
                state.inline_selections.pop();
                if cycle_detector.current_vertex() == Some(res)
                    && matches!(&state.arena.vertex(res).value, VertexValue::Bottom(b) if b.kind == BottomKind::Cycle)
                {
                    return state.arena.alloc_val(
                        VertexValue::bottom(BottomKind::StructuralCycle, "structural cycle", span),
                        span,
                    );
                }
            }
            if label.is_definition()
                && let Some(closed) = close_implicit_list(res, span, &mut state.arena)
            {
                return closed;
            }
            if label.is_definition()
                && matches!(state.arena.vertex(res).value, VertexValue::Struct(_))
            {
                let is_pkg_base = matches!(
                    state.arena.vertex(base_vid).value,
                    VertexValue::Builtin(BuiltinTarget::CuePackage { .. })
                );
                let allow_sib = current_allow_siblings(env, state);
                let can_cache_def = is_pkg_base
                    && state.arena.vertex(res).state == EvalState::Evaluated
                    && state.eval_delegations.is_empty()
                    && state.speculative_redirects.is_empty()
                    && state.transient_cycles.is_empty()
                    && state.pending_cycle_checks.is_empty()
                    && state.active_parent_groups.is_empty()
                    && !cycle_detector.is_visiting_struct(res)
                    && !cycle_detector.is_evaluating(res)
                    && !state.active_expand.contains(&res);
                let res_epoch = state.arena.vertex(res).epoch;
                if can_cache_def
                    && let Some(cached) = state.cached_closed_def(res, allow_sib)
                    && !cycle_detector.is_visiting_struct(cached)
                    && !cycle_detector.is_evaluating(cached)
                {
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        cached,
                        &pgroups,
                        state,
                        span,
                    );
                }
                let mut recipes = Vec::new();
                let mut extra = Vec::new();
                let cm = CloseMode::RecursiveClosed {
                    allow_embedding_siblings: allow_sib,
                };
                if try_unwrap_vertex_recipes(
                    res,
                    cm,
                    span,
                    &mut recipes,
                    &mut extra,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                ) {
                    let closed_v = state.arena.alloc_vertex(Vertex::new(span));
                    let caller_env = state.arena.vertex(res).conjuncts.first().map(|c| c.env);
                    crate::engine::eval_struct_recipes_with_caller_env(
                        closed_v,
                        &recipes,
                        &extra,
                        caller_env,
                        span,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                    if can_cache_def
                        && state.eval_delegations.is_empty()
                        && state.speculative_redirects.is_empty()
                        && state.transient_cycles.is_empty()
                        && state.pending_cycle_checks.is_empty()
                        && state.arena.vertex(closed_v).state == EvalState::Evaluated
                        && !matches!(state.arena.vertex(closed_v).value, VertexValue::Bottom(_))
                        && !has_hard_bottom_recursive(
                            &state.arena.vertex(closed_v).value,
                            &state.arena,
                        )
                    {
                        state.cache_closed_def(res, allow_sib, res_epoch, closed_v);
                    }
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        closed_v,
                        &pgroups,
                        state,
                        span,
                    );
                }
            }
            res
        }
        HirExpr::Index { base, index, span } => eval_index(
            base,
            index,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Slice {
            base,
            low,
            high,
            open_by_default,
            span,
        } => eval_slice(
            base,
            low,
            high,
            open_by_default && !close_mode.is_closed(),
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Call {
            func,
            args,
            ellipsis: _,
            span,
        } => eval_call(
            func,
            args,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Unary { op, expr, span } => eval_unary(
            op,
            expr,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Bound { op, expr, span } => eval_bound(
            op,
            expr,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Binary { op, lhs, rhs, span } => eval_binary(
            expr_id,
            op,
            lhs,
            rhs,
            env,
            close_mode,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        HirExpr::Disjunction {
            arms,
            has_defaults,
            span,
        } => {
            // A recursive instance will be constrained by its caller. Defer
            // walking its children until then, so rejected alternatives cannot
            // instantiate the entire disjunction again.
            let recursive = state.active_disjunctions.contains(&expr_id);
            state.active_disjunctions.push(expr_id);
            let arm_list: Vec<_> = state.hir.disjunction_arms(arms).to_vec();
            let mut branches = Vec::with_capacity(arm_list.len());
            for arm in arm_list {
                let vid = eval_expr_with_policies(
                    arm.expr,
                    env,
                    close_mode,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
                // A bare self-reference contributes no constraint to a
                // disjunction. Keep it as top so a later conjunct can refine it.
                if cycle_detector.current_vertex() == Some(vid)
                    && matches!(&state.arena.vertex(vid).value, VertexValue::Bottom(b) if b.kind == BottomKind::Cycle)
                {
                    branches.push((
                        arm.is_default,
                        state.arena.alloc_val(VertexValue::Top, span),
                    ));
                    continue;
                }
                // A selector can read a sibling while a field of that
                // sibling is being evaluated. Only a value that contains
                // the disjunction creates a structural cycle here.
                if cycle_detector.is_visiting_struct(vid)
                    && scope_contains_vertex(env, vid, &state.arena)
                {
                    let bot = state.arena.alloc_val(
                        VertexValue::bottom(
                            BottomKind::StructuralCycle,
                            "structural cycle",
                            span,
                        ),
                        span,
                    );
                    branches.push((arm.is_default, bot));
                    continue;
                }
                if !recursive {
                    materialize_regular_for_disjunction(
                        vid,
                        0,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                }
                branches.push((arm.is_default, vid));
            }
            state.active_disjunctions.pop();
            let norm = normalize_checked_disjunction(
                branches,
                has_defaults,
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            state.arena.alloc_val(norm, span)
        }
        HirExpr::PostfixOpen { expr, span } => {
            let inner = eval_expr_with_policies(
                expr,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let mut val = state.arena.vertex(inner).value.clone();
            closedness.apply_postfix_open(&mut val, &mut state.arena);
            let out_vid = state.arena.alloc_val(val, span);
            state.arena.vertex_mut(out_vid).postfix_opened = true;
            out_vid
        }
        HirExpr::PostfixOptional { expr, span } => {
            let inner = eval_expr_with_policies(
                expr,
                env,
                close_mode,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let mut val = state.arena.vertex(inner).value.clone();
            if let VertexValue::Bottom(ref mut b) = val
                && b.kind.is_incomplete()
            {
                b.optional_miss = true;
            }
            state.arena.alloc_val(val, span)
        }
        HirExpr::ValueAlias { alias, expr, span } => {
            let target_vid = state.arena.alloc_vertex(Vertex::new(span));
            let alias_env = state.arena.alloc_env(EnvFrame {
                kind: ScopeKind::ValueAlias,
                parent: Some(env),
                vertex: None,
                pkg_id: state.arena.env(env).pkg_id,
                eval_pkg: state.arena.env(env).eval_pkg,
                hir_struct: None,
                lets: SmallVec::new(),
                aliases: smallvec::smallvec![(alias.slot, SlotSource::Vertex(target_vid))],
                close_mode,
                closed_group: state.arena.env(env).closed_group,
            });
            state.arena.vertex_mut(target_vid).conjuncts.push(Conjunct {
                env: alias_env,
                source: ConjunctSource::Expr(expr),
                close_mode,
                span,
                caller_env: None,
            });
            eval_vertex_with_policies(
                target_vid,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            target_vid
        }
        HirExpr::Error(span) => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::EvalError, "syntax/compile error expression", span),
            span,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_ref<R, B, C, CD, DR>(
    reference: ResolvedRef,
    env: EnvId,
    close_mode: CloseMode,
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
    match reference {
        // Read the live enclosing value without forcing its other fields.
        // The runtime list frame, when present, takes precedence over the
        // lexical struct stored by name resolution.
        ResolvedRef::SelfValue { .. } | ResolvedRef::Universe(UniverseSymbol::SelfValue) => {
            if let Some(v) = enclosing_value(env, &state.arena) {
                state.resolve_speculative(v)
            } else {
                state
                    .arena
                    .alloc_val(eval_universe(UniverseSymbol::SelfValue), span)
            }
        }
        ResolvedRef::Universe(sym) => {
            let vv = eval_universe(sym);
            state.arena.alloc_val(vv, span)
        }
        ResolvedRef::Import { import_id } => {
            let package = eval_import(import_id, env, span, state);
            if let VertexValue::Builtin(BuiltinTarget::CuePackage { root_vertex, .. }) = package {
                eval_vertex_with_policies(
                    root_vertex,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
                root_vertex
            } else {
                state.arena.alloc_val(package, span)
            }
        }
        ResolvedRef::Field { depth, label } => {
            let Some(target_env) = walk_env_depth(env, depth, &state.arena) else {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "invalid scope depth", span),
                    span,
                );
            };
            let Some(struct_vid) = state.arena.env(target_env).vertex else {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "missing struct vertex in scope", span),
                    span,
                );
            };
            let res = eval_struct_field_lookup(
                struct_vid,
                label,
                false,
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if label.is_definition()
                && let Some(closed) = close_implicit_list(res, span, &mut state.arena)
            {
                return closed;
            }
            let has_evaluating_field = match &state.arena.vertex(res).value {
                VertexValue::Struct(st) => st.fields.iter().any(|f| {
                    state.arena.vertex(f.value).state == EvalState::Evaluating
                        || state
                            .speculative_redirects
                            .iter()
                            .any(|&(from, _)| from == f.value)
                }),
                _ => false,
            };
            if label.is_definition()
                && state.arena.vertex(res).state == EvalState::Evaluated
                && !has_evaluating_field
                // A pattern or selector inspecting the definition currently
                // being closed must read its lexical source. Replaying the
                // same recipes here would keep making fresh field vertices,
                // bypassing the cycle detector and partial-value redirects.
                && !state.active_def_lookups.contains(&res)
                && matches!(state.arena.vertex(res).value, VertexValue::Struct(_))
            {
                if state.eval_depth > 1024 {
                    return state.arena.alloc_val(
                        VertexValue::bottom(
                            BottomKind::StructuralCycle,
                            "structural evaluation depth exceeded",
                            span,
                        ),
                        span,
                    );
                }
                // Nested definitions are cached per source vertex too, once their enclosing
                // struct is fully evaluated (its fields can no longer change).
                let is_pkg_root = state.arena.env(target_env).kind == ScopeKind::PackageRoot
                    || state.arena.vertex(struct_vid).state == EvalState::Evaluated;
                let allow_sib = current_allow_siblings(target_env, state);
                let can_read_def = is_pkg_root
                    && (state.speculative_redirects.is_empty() || state.speculative_hits == 0)
                    && state.transient_cycles.is_empty()
                    && state.pending_cycle_checks.is_empty()
                    && !cycle_detector.is_visiting_struct(res)
                    && !cycle_detector.is_evaluating(res)
                    && !state.active_expand.contains(&res);
                let can_cache_def = can_read_def
                    && state.eval_delegations.is_empty()
                    && state.active_parent_groups.is_empty();
                let res_epoch = state.arena.vertex(res).epoch;
                if can_read_def
                    && let Some(cached) = state.cached_closed_def(res, allow_sib)
                    && !cycle_detector.is_visiting_struct(cached)
                    && !cycle_detector.is_evaluating(cached)
                {
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        cached,
                        &pgroups,
                        state,
                        span,
                    );
                }
                if !cycle_detector.is_visiting_struct(res) && !state.active_expand.contains(&res) {
                    materialize_vertex_with_policies(
                        res,
                        1,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                }
                let res_origins = state.arena.vertex(res).origin_structs.clone();
                let mut recipes = Vec::new();
                let mut extra = Vec::new();
                let cm = CloseMode::RecursiveClosed {
                    allow_embedding_siblings: allow_sib,
                };
                if try_unwrap_vertex_recipes(
                    res,
                    cm,
                    span,
                    &mut recipes,
                    &mut extra,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                ) {
                    let key = compute_recipes_conjunct_key(&recipes, &extra, state);
                    let conj_count = recipes.len() + extra.len();
                    let closed_v = state.arena.alloc_vertex(Vertex::new(span));
                    if let Err(cyc) = cycle_detector.enter_struct_path_with_key(
                        closed_v,
                        &res_origins,
                        conj_count,
                        key,
                        span,
                    ) {
                        return state.arena.alloc_val(VertexValue::Bottom(cyc), span);
                    }
                    state.closed_def_origins.insert(closed_v, res);
                    state.active_def_lookups.push(res);
                    let caller_env = state.arena.vertex(res).conjuncts.first().map(|c| c.env);
                    state.eval_depth += 1;
                    crate::engine::eval_struct_recipes_with_caller_env(
                        closed_v,
                        &recipes,
                        &extra,
                        caller_env,
                        span,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                    state.eval_depth -= 1;
                    state.active_def_lookups.pop();
                    cycle_detector.exit_struct_path();
                    if can_cache_def
                        && state.eval_delegations.is_empty()
                        && state.speculative_redirects.is_empty()
                        && state.transient_cycles.is_empty()
                        && state.pending_cycle_checks.is_empty()
                        && state.arena.vertex(closed_v).state == EvalState::Evaluated
                        && !matches!(state.arena.vertex(closed_v).value, VertexValue::Bottom(_))
                        && !has_hard_bottom_recursive(
                            &state.arena.vertex(closed_v).value,
                            &state.arena,
                        )
                    {
                        state.cache_closed_def(res, allow_sib, res_epoch, closed_v);
                    }
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        closed_v,
                        &pgroups,
                        state,
                        span,
                    );
                }
            } else if label.is_definition()
                && state.arena.vertex(res).state == EvalState::Evaluated
                && let VertexValue::Disjunction(d) = state.arena.vertex(res).value.clone()
            {
                // Nested definitions are cached per source vertex too, once their enclosing
                // struct is fully evaluated (its fields can no longer change).
                let is_pkg_root = state.arena.env(target_env).kind == ScopeKind::PackageRoot
                    || state.arena.vertex(struct_vid).state == EvalState::Evaluated;
                let allow_sib = current_allow_siblings(target_env, state);
                let can_read_def = is_pkg_root
                    && (state.speculative_redirects.is_empty() || state.speculative_hits == 0)
                    && state.transient_cycles.is_empty()
                    && state.pending_cycle_checks.is_empty()
                    && !cycle_detector.is_visiting_struct(res)
                    && !cycle_detector.is_evaluating(res)
                    && !state.active_expand.contains(&res);
                let can_cache_def = can_read_def
                    && state.eval_delegations.is_empty()
                    && state.active_parent_groups.is_empty();
                let res_epoch = state.arena.vertex(res).epoch;
                if can_read_def
                    && let Some(cached) = state.cached_closed_def(res, allow_sib)
                    && !cycle_detector.is_visiting_struct(cached)
                    && !cycle_detector.is_evaluating(cached)
                {
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        cached,
                        &pgroups,
                        state,
                        span,
                    );
                }
                let cm = CloseMode::RecursiveClosed {
                    allow_embedding_siblings: allow_sib,
                };
                let mut closed_branches = Vec::with_capacity(d.variants.len());
                let mut changed = false;
                for b in &d.variants {
                    let b_v = state.arena.vertex(b.vertex);
                    if let VertexValue::Struct(st) = &b_v.value
                        && !st.has_ellipsis
                        && st.closed_sets.is_empty()
                        && b_v.is_explicit_unify
                    {
                        let mut value = b_v.value.clone();
                        closedness.apply_close(&mut value, &state.arena, span);
                        let cv = state.arena.alloc_val(value, span);
                        closed_branches.push((b.is_default, cv));
                        changed = true;
                        continue;
                    }
                    let is_plain_open_lit = matches!(
                        &b_v.value,
                        VertexValue::Struct(b_st)
                            if !b_st.is_closed
                                && b_st.closed_sets.is_empty()
                                && b_st.fields.iter().all(|f| !f.label.is_hidden())
                    ) && b_v.conjuncts.len() == 1
                        && matches!(
                            b_v.conjuncts[0].source,
                            ConjunctSource::Struct(_)
                                | ConjunctSource::Expr(_) if {
                                    let opt_sid = match b_v.conjuncts[0].source {
                                        ConjunctSource::Struct(sid) => Some(sid),
                                        ConjunctSource::Expr(eid) => match state.hir.expr(eid) {
                                            HirExpr::Struct { struct_id, .. } => Some(*struct_id),
                                            _ => None,
                                        },
                                        _ => None,
                                    };
                                    opt_sid.is_some_and(|sid| {
                                        let hs = state.hir.hir_struct(sid);
                                        hs.embeddings.is_empty()
                                            && hs.comprehensions.is_empty()
                                            && hs.patterns.is_empty()
                                            && !hs.has_ellipsis
                                    })
                                }
                        );
                    if is_plain_open_lit {
                        let mut recipes = Vec::new();
                        let mut extra = Vec::new();
                        if try_unwrap_vertex_recipes(
                            b.vertex,
                            cm,
                            span,
                            &mut recipes,
                            &mut extra,
                            state,
                            unifier,
                            bound_checker,
                            closedness,
                            cycle_detector,
                            default_resolver,
                        ) {
                            let cv = state.arena.alloc_vertex(Vertex::new(span));
                            let caller_env = state
                                .arena
                                .vertex(b.vertex)
                                .conjuncts
                                .first()
                                .map(|c| c.env);
                            crate::engine::eval_struct_recipes_with_caller_env(
                                cv,
                                &recipes,
                                &extra,
                                caller_env,
                                span,
                                state,
                                unifier,
                                bound_checker,
                                closedness,
                                cycle_detector,
                                default_resolver,
                            );
                            closed_branches.push((b.is_default, cv));
                            changed = true;
                            continue;
                        }
                    }
                    closed_branches.push((b.is_default, b.vertex));
                }
                if changed {
                    let norm = default_resolver.normalize_disjunction_with_hir(
                        closed_branches,
                        d.has_marked_default,
                        &mut state.arena,
                        state.hir,
                        span,
                    );
                    let out_vid = state.arena.alloc_val(norm, span);
                    if can_cache_def
                        && state.eval_delegations.is_empty()
                        && state.speculative_redirects.is_empty()
                        && state.transient_cycles.is_empty()
                        && state.pending_cycle_checks.is_empty()
                        && !matches!(state.arena.vertex(out_vid).value, VertexValue::Bottom(_))
                    {
                        state.cache_closed_def(res, allow_sib, res_epoch, out_vid);
                    }
                    let pgroups = crate::engine::collect_parent_groups(env, state);
                    return crate::engine::attach_parent_groups_to_vertex(
                        out_vid,
                        &pgroups,
                        state,
                        span,
                    );
                }
            }
            // A plain field reference may return a previously materialized
            // value. Treat its outer boundary as if the literal were inlined.
            // Descend only when a nested field is actually selected.
            if !label.is_definition()
                && !close_mode.is_closed()
                && let VertexValue::Struct(ref st) = state.arena.vertex(res).value
                && st.closed_sets.iter().any(|cs| cs.from_enclosing_def)
            {
                let mut cloned = (**st).clone();
                cloned.closed_sets.retain(|cs| !cs.from_enclosing_def);
                cloned.is_closed = !cloned.closed_sets.is_empty();
                return state.arena.alloc_val(VertexValue::struct_val(cloned), span);
            }
            res
        }
        ResolvedRef::Let { depth, slot } => {
            let Some(target_env) = walk_env_depth(env, depth, &state.arena) else {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "invalid let scope depth", span),
                    span,
                );
            };
            lookup_let_slot(
                target_env,
                slot,
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            )
        }
        ResolvedRef::Alias { depth, slot } => {
            let Some(target_env) = walk_env_depth(env, depth, &state.arena) else {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "invalid alias scope depth", span),
                    span,
                );
            };
            lookup_alias_slot(
                target_env,
                slot,
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_struct_field_lookup<R, B, C, CD, DR>(
    struct_vertex: VertexId,
    label: LabelId,
    as_selector: bool,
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
    let struct_vertex = state.resolve_speculative(struct_vertex);
    if state.arena.vertex(struct_vertex).state == EvalState::Unstarted {
        eval_vertex_with_policies(
            struct_vertex,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
    } else if state.arena.vertex(struct_vertex).state == EvalState::Evaluating {
        return state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Cycle, "reference cycle detected", span),
            span,
        );
    }

    enum FieldLookupPlan {
        Bottom(BottomPayload),
        StructHit {
            is_optional: bool,
            value: VertexId,
        },
        StructMiss {
            is_eval_err: bool,
        },
        DisjunctionDefault(VertexId),
        DisjunctionAmbig,
        StdlibPkg(String),
        CuePkg(VertexId),
        IncompleteOther,
        ConflictOther(&'static str),
    }

    let plan = match &state.arena.vertex(struct_vertex).value {
        VertexValue::Bottom(b) => FieldLookupPlan::Bottom(b.clone()),
        VertexValue::Struct(st) => {
            if as_selector && let Some(reason) = st.pending_error() {
                FieldLookupPlan::Bottom(reason)
            } else if let Some(slot) = st.get_field(label) {
                FieldLookupPlan::StructHit {
                    is_optional: slot.constraint == FieldConstraint::Optional,
                    value: slot.value,
                }
            } else {
                let is_eval_err = as_selector
                    && (st.is_closed
                        || state.arena.vertex(struct_vertex).conjuncts.iter().any(|c| {
                            let mut scope = Some(c.env);
                            while let Some(id) = scope {
                                let frame = state.arena.env(id);
                                if frame
                                    .vertex
                                    .is_some_and(|v| state.arena.vertex(v).is_definition)
                                {
                                    return true;
                                }
                                scope = frame.parent;
                            }
                            false
                        }))
                    && !st.has_ellipsis
                    && st.patterns.is_empty()
                    && state.arena.vertex(struct_vertex).state == EvalState::Evaluated;
                FieldLookupPlan::StructMiss { is_eval_err }
            }
        }
        VertexValue::Disjunction(disj) => {
            if let Some(dv) = default_resolver.default_vertex(disj) {
                FieldLookupPlan::DisjunctionDefault(dv)
            } else {
                FieldLookupPlan::DisjunctionAmbig
            }
        }
        VertexValue::Builtin(BuiltinTarget::StdlibPkg { import_path }) => {
            FieldLookupPlan::StdlibPkg(import_path.clone())
        }
        VertexValue::Builtin(BuiltinTarget::CuePackage { root_vertex, .. }) => {
            FieldLookupPlan::CuePkg(*root_vertex)
        }
        VertexValue::Top | VertexValue::Bound(_) | VertexValue::Validator(_) => {
            FieldLookupPlan::IncompleteOther
        }
        other => FieldLookupPlan::ConflictOther(kind_label(other)),
    };

    match plan {
        FieldLookupPlan::Bottom(b) => state.arena.alloc_val(VertexValue::Bottom(b), span),
        FieldLookupPlan::StructHit { is_optional, value } => {
            if is_optional {
                let name = state.hir.label(label);
                return state.arena.alloc_val(
                    VertexValue::Bottom(BottomPayload::optional_miss(
                        format!("optional field '{name}' is not present"),
                        span,
                    )),
                    span,
                );
            }
            let child = state.resolve_speculative(value);
            if child == value
                && !label.is_definition()
                && !state.active_disjunctions.is_empty()
                && state.arena.vertex(child).state == EvalState::Evaluating
                && alternatives::defer(cycle_detector.cycle_path(child), state)
            {
                return state.arena.alloc_val(VertexValue::Top, span);
            }
            // While testing a schema, a redirect can point straight back
            // to the value being tested. Its own unfinished definition
            // cannot independently establish or disprove that match.
            if child != value
                && !state.arena.active_matches.is_empty()
                && cycle_detector.is_evaluating(value)
                && let Some(reader) = cycle_detector.current_vertex()
                && let Some(subject) =
                    crate::schema_match::recursive_input(&mut state.arena, child, reader)
            {
                return subject;
            }
            // A definition referenced by one of its own alternatives has no
            // final value yet. Do not write a cycle bottom into the definition
            // while probing the branch. Its caller can supply the selector
            // constraints needed to resolve the reference.
            if label.is_definition()
                && cycle_detector.is_evaluating(value)
                && (child != value
                    || (!state.active_disjunctions.is_empty()
                        && cycle_detector.current_vertex().is_some_and(|reader| {
                            state.arena.vertex(reader).state != EvalState::StructExpanding
                        })))
            {
                if let Some(reader) = cycle_detector.current_vertex()
                    && reader != value
                    && !state.deferred_references.contains(&(value, reader))
                {
                    state.deferred_references.push((value, reader));
                }
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        "unresolved recursive definition",
                        span,
                    ),
                    span,
                );
            }
            let def_origin = state.closed_def_origins.get(&struct_vertex).copied();
            // A direct expression can bypass the enclosing struct's field
            // order. Nested lookups already have an active reader. Starting
            // a plan on each of them can repeatedly walk a cyclic chain.
            if def_origin.is_none()
                && state.eval_depth <= 1
                && !cycle_detector.is_visiting_struct(struct_vertex)
                && child == value
                && label.is_regular()
                && state.arena.vertex(child).state == EvalState::Unstarted
                && state.speculative_redirects.is_empty()
                && state.active_disjunctions.is_empty()
                && let Some(inputs) =
                    siblings::prerequisites(struct_vertex, label, &state.arena, state.hir)
            {
                // A struct shell is insufficient. Its list elements may
                // reference the previous sibling, so visiting them only at
                // the end would reintroduce the full recursive walk.
                for input in inputs {
                    materialize_vertex_with_policies(
                        input,
                        1,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                }
            }
            if let Some(res_def) = def_origin {
                state.active_def_lookups.push(res_def);
            }
            eval_vertex_with_policies(
                child,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if def_origin.is_some() {
                state.active_def_lookups.pop();
            }
            child
        }
        FieldLookupPlan::StructMiss { is_eval_err } => {
            if state.arena.vertex(struct_vertex).state == EvalState::StructExpanding
                && cycle_detector.is_evaluating(struct_vertex)
            {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::Cycle, "reference cycle detected", span),
                    span,
                );
            }
            let name = state.hir.label(label);
            let msg = if as_selector {
                format!("undefined field '{name}'")
            } else {
                format!("reference '{name}' not found")
            };
            let mut payload = BottomPayload::optional_miss(msg, span);
            if is_eval_err {
                payload.kind = BottomKind::EvalError;
            }
            state.arena.alloc_val(VertexValue::Bottom(payload), span)
        }
        FieldLookupPlan::DisjunctionDefault(dv) => eval_struct_field_lookup(
            dv,
            label,
            as_selector,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        FieldLookupPlan::DisjunctionAmbig => {
            let name = state.hir.label(label);
            state.arena.alloc_val(
                VertexValue::bottom(
                    BottomKind::Incomplete,
                    format!("cannot select '{name}' on ambiguous disjunction"),
                    span,
                ),
                span,
            )
        }
        FieldLookupPlan::StdlibPkg(import_path) => {
            let sym_name = state.hir.label(label).to_string();
            match state.stdlib.lookup(&import_path, &sym_name) {
                Some(StdlibMember::Constant(mv)) => {
                    let vv = materialized_to_vertex_value(
                        mv.clone(),
                        &mut state.arena,
                        state.hir.interner_mut(),
                        span,
                    );
                    state.arena.alloc_val(vv, span)
                }
                Some(StdlibMember::Builtin(b)) => {
                    let b_arc = Arc::clone(b);
                    state.arena.alloc_val(
                        VertexValue::Builtin(BuiltinTarget::StdlibFn(b_arc)),
                        span,
                    )
                }
                None => state.arena.alloc_val(
                    VertexValue::Bottom(BottomPayload::optional_miss(
                        format!("undefined field '{sym_name}' in package '{import_path}'"),
                        span,
                    )),
                    span,
                ),
            }
        }
        FieldLookupPlan::CuePkg(root_vertex) => eval_struct_field_lookup(
            root_vertex,
            label,
            true,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        FieldLookupPlan::IncompleteOther => {
            let name = state.hir.label(label);
            state.arena.alloc_val(
                VertexValue::Bottom(BottomPayload::optional_miss(
                    format!("cannot select '{name}' on incomplete value"),
                    span,
                )),
                span,
            )
        }
        FieldLookupPlan::ConflictOther(kind_str) => {
            let name = state.hir.label(label);
            state.arena.alloc_val(
                VertexValue::bottom(
                    BottomKind::Conflict,
                    format!("cannot select '{name}' on {kind_str}"),
                    span,
                ),
                span,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_interpolate<R, B, C, CD, DR>(
    is_bytes: bool,
    parts: rscue_core::IdxRange<rscue_hir::HirInterpPartId>,
    env: EnvId,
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
    let part_list: SmallVec<[_; 8]> = state.hir.interp_parts(parts).iter().cloned().collect();
    if is_bytes {
        let mut buf: Vec<u8> = Vec::new();
        for p in part_list {
            match p {
                HirInterpPart::Bytes { value, .. } => {
                    buf.extend_from_slice(state.hir.bytes(value));
                }
                HirInterpPart::Str { value, .. } => {
                    buf.extend_from_slice(state.hir.str(value).as_bytes());
                }
                HirInterpPart::Expr { expr, span: pspan } => {
                    let vid = eval_expr_with_policies(
                        expr,
                        env,
                        CloseMode::Open,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                    let val = operand_value(vid, &state.arena);
                    match val {
                        VertexValue::Bottom(b) => {
                            return state.arena.alloc_val(VertexValue::Bottom(b.clone()), pspan);
                        }
                        VertexValue::Bytes {
                            concrete: Some(b), ..
                        } => buf.extend_from_slice(b),
                        VertexValue::String {
                            concrete: Some(s), ..
                        } => buf.extend_from_slice(s.as_bytes()),
                        VertexValue::Int {
                            concrete: Some(i), ..
                        } => buf.extend_from_slice(i.to_string().as_bytes()),
                        VertexValue::Float {
                            concrete: Some(f), ..
                        } => buf.extend_from_slice(f.to_string().as_bytes()),
                        VertexValue::Bool(Some(b)) => {
                            buf.extend_from_slice(if *b { b"true" } else { b"false" });
                        }
                        other if is_incomplete_value(other) => {
                            return state.arena.alloc_val(
                                VertexValue::bottom(
                                    BottomKind::Incomplete,
                                    "incomplete interpolation argument",
                                    pspan,
                                ),
                                pspan,
                            );
                        }
                        other => {
                            return state.arena.alloc_val(
                                VertexValue::bottom(
                                    BottomKind::EvalError,
                                    format!(
                                        "invalid interpolation: cannot use {} as (bool|string|bytes|number)",
                                        kind_label(other)
                                    ),
                                    pspan,
                                ),
                                pspan,
                            );
                        }
                    }
                }
            }
        }
        state.arena.alloc_val(VertexValue::bytes(buf), span)
    } else {
        let mut buf = String::new();
        let mut first_incomplete: Option<(BottomPayload, Span)> = None;
        for p in part_list {
            match p {
                HirInterpPart::Str { value, .. } => buf.push_str(state.hir.str(value)),
                HirInterpPart::Bytes { value, .. } => {
                    push_valid_utf8_or_replacement(&mut buf, state.hir.bytes(value));
                }
                HirInterpPart::Expr { expr, span: pspan } => {
                    let vid = eval_expr_with_policies(
                        expr,
                        env,
                        CloseMode::Open,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                    let val = operand_value(vid, &state.arena);
                    match val {
                        VertexValue::Bottom(b) if !b.kind.is_incomplete() => {
                            return state.arena.alloc_val(VertexValue::Bottom(b.clone()), pspan);
                        }
                        VertexValue::Bottom(b) => {
                            if first_incomplete.is_none() {
                                first_incomplete = Some((b.clone(), pspan));
                            }
                        }
                        VertexValue::String {
                            concrete: Some(s), ..
                        } => buf.push_str(s),
                        VertexValue::Bytes {
                            concrete: Some(b), ..
                        } => push_valid_utf8_or_replacement(&mut buf, b),
                        VertexValue::Int {
                            concrete: Some(i), ..
                        } => buf.push_str(&i.to_string()),
                        VertexValue::Float {
                            concrete: Some(f), ..
                        } => buf.push_str(&format_cue_float_interp(f)),
                        VertexValue::Bool(Some(b)) => {
                            buf.push_str(if *b { "true" } else { "false" });
                        }
                        other if is_incomplete_value(other) => {
                            if first_incomplete.is_none() {
                                first_incomplete = Some((
                                    BottomPayload::new(
                                        BottomKind::Incomplete,
                                        "incomplete interpolation argument",
                                        pspan,
                                    ),
                                    pspan,
                                ));
                            }
                        }
                        other => {
                            return state.arena.alloc_val(
                                VertexValue::bottom(
                                    BottomKind::EvalError,
                                    format!(
                                        "invalid interpolation: cannot use {} as (bool|string|bytes|number)",
                                        kind_label(other)
                                    ),
                                    pspan,
                                ),
                                pspan,
                            );
                        }
                    }
                }
            }
        }
        if let Some((b, pspan)) = first_incomplete {
            return state.arena.alloc_val(VertexValue::Bottom(b), pspan);
        }
        state.arena.alloc_val(VertexValue::string(buf), span)
    }
}

fn push_valid_utf8_or_replacement(out: &mut String, bytes: &[u8]) {
    let mut prev_invalid = false;
    for chunk in bytes.utf8_chunks() {
        if !chunk.valid().is_empty() {
            out.push_str(chunk.valid());
            prev_invalid = false;
        }
        if !chunk.invalid().is_empty() && !prev_invalid {
            out.push('\u{FFFD}');
            prev_invalid = true;
        }
    }
}

fn format_cue_float_interp(f: &rscue_core::CueFloat) -> String {
    let (mant, scale) = f.as_bigdecimal().as_bigint_and_exponent();
    if scale < 0 {
        let neg = mant.sign() == num_bigint::Sign::Minus;
        let digits = mant.magnitude().to_string();
        let exp = (-scale) + (digits.len() as i64) - 1;
        let mut s = if neg { "-".to_string() } else { String::new() };
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            s.push(first);
        }
        let rest: String = chars.collect();
        if !rest.is_empty() {
            s.push('.');
            s.push_str(&rest);
        }
        s.push_str(&format!("E+{exp}"));
        s
    } else {
        f.to_string()
    }
}

// A reference to #D closes its implicit list tail without changing the
// original vertex. Explicit ellipses continue to admit typed elements.
fn close_implicit_list(
    vid: VertexId,
    span: Span,
    arena: &mut crate::graph::EvalArena,
) -> Option<VertexId> {
    let VertexValue::List(list) = &arena.vertex(vid).value else {
        return None;
    };
    if !list.is_open || list.open_elem.is_some() {
        return None;
    }
    let mut closed = (**list).clone();
    closed.is_open = false;
    Some(arena.alloc_val(VertexValue::list_val(closed), span))
}

#[allow(clippy::too_many_arguments)]
fn eval_list<R, B, C, CD, DR>(
    elems: rscue_core::IdxRange<rscue_hir::HirExprItemId>,
    ellipsis: Option<rscue_hir::HirListEllipsis>,
    open_by_default: bool,
    env: EnvId,
    close_mode: CloseMode,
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
    // Only self needs a list frame. Ordinary references still count
    // lexical scopes as they did during name resolution.
    let env = if state.hir.uses_self() {
        let parent = state.arena.env(env);
        state.arena.alloc_env(EnvFrame {
            kind: ScopeKind::List,
            parent: Some(env),
            vertex: None,
            pkg_id: parent.pkg_id,
            eval_pkg: parent.eval_pkg,
            hir_struct: None,
            lets: SmallVec::new(),
            aliases: SmallVec::new(),
            close_mode,
            closed_group: parent.closed_group,
        })
    } else {
        env
    };
    let elem_exprs: Vec<_> = state.hir.expr_list(elems).to_vec();
    let mut out_elems: Vec<VertexId> = Vec::with_capacity(elem_exprs.len());
    for eid in elem_exprs {
        if let HirExpr::Comprehension { comp_id, .. } = state.hir.expr(eid).clone() {
            match expand_comprehension_raw(
                None,
                comp_id,
                env,
                close_mode,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            ) {
                // Install the entire list before evaluating any yielded
                // element. A later element may select an earlier one.
                Ok(spliced) => {
                    out_elems.extend(spliced.into_iter().map(|item| yield_vertex(item, state)))
                }
                Err(b) => return state.arena.alloc_val(VertexValue::Bottom(b), span),
            }
        } else {
            let item_vid = state.arena.alloc_conjunct(Conjunct {
                env,
                source: ConjunctSource::Expr(eid),
                close_mode: close_mode.child_mode(),
                span: state.hir.expr(eid).span(),
                caller_env: None,
            });
            out_elems.push(item_vid);
        }
    }

    let (is_open, open_elem) = if let Some(ell) = ellipsis {
        let oe = match ell.ty {
            Some(ty_expr) => state.arena.alloc_conjunct(Conjunct {
                env,
                source: ConjunctSource::Expr(ty_expr),
                close_mode: close_mode.child_mode(),
                span: ell.span,
                caller_env: None,
            }),
            None => state.arena.alloc_val(VertexValue::Top, ell.span),
        };
        (true, Some(oe))
    } else {
        // An implicit open tail admits additional elements during unification,
        // while the fixed prefix is concrete for len, indexing, and export.
        (open_by_default && !close_mode.is_closed(), None)
    };

    let list = state.arena.alloc_val(
        VertexValue::list_val(ListData {
            elems: out_elems,
            can_reopen: open_by_default,
            closed_by_definition: close_mode.is_closed(),
            is_open,
            open_elem,
            validators: SmallVec::new(),
        }),
        span,
    );
    if state.arena.env(env).kind == ScopeKind::List {
        state.arena.env_mut(env).vertex = Some(list);
    }
    list
}

#[allow(clippy::too_many_arguments)]
fn eval_index<R, B, C, CD, DR>(
    base: HirExprId,
    index: HirExprId,
    env: EnvId,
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
    let base_raw = eval_expr_with_policies(
        base,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    let base_vid = state.resolve_speculative(base_raw);
    let idx_vid = eval_expr_with_policies(
        index,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );

    let bval = operand_value(base_vid, &state.arena).clone();
    let ival = operand_value(idx_vid, &state.arena).clone();

    if let VertexValue::Bottom(b) = bval {
        return state.arena.alloc_val(VertexValue::Bottom(b), span);
    }
    if let VertexValue::Bottom(b) = ival {
        return state.arena.alloc_val(VertexValue::Bottom(b), span);
    }

    // An index that might become a string or integer remains deferred.
    // A bare top or a known, incompatible type is an invalid index even
    // in partial evaluation. An incomplete base must still defer first.
    if matches!(bval, VertexValue::Struct(_) | VertexValue::List(_))
        && matches!(
            ival,
            VertexValue::Top
                | VertexValue::Bool(_)
                | VertexValue::Bytes { .. }
                | VertexValue::Float { .. }
        )
    {
        return state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::EvalError,
                format!("invalid index (invalid type {})", kind_label(&ival)),
                span,
            ),
            span,
        );
    }

    match bval {
        VertexValue::Struct(st) => {
            if let Some(reason) = st.pending_error() {
                return state.arena.alloc_val(VertexValue::Bottom(reason), span);
            }
            let VertexValue::String {
                concrete: Some(key),
                ..
            } = ival
            else {
                return if is_incomplete_value(&ival) {
                    state.arena.alloc_val(
                        VertexValue::bottom(BottomKind::Incomplete, "incomplete struct index", span),
                        span,
                    )
                } else {
                    state.arena.alloc_val(
                        VertexValue::bottom(
                            BottomKind::EvalError,
                            format!("invalid struct index of type {}", kind_label(&ival)),
                            span,
                        ),
                        span,
                    )
                };
            };
            let label = state
                .hir
                .interner_mut()
                .intern_label(&key, LabelKind::Regular, None);
            if let Some(slot) = st.get_field(label) {
                if slot.constraint == FieldConstraint::Optional {
                    return state.arena.alloc_val(
                        VertexValue::Bottom(BottomPayload::optional_miss(
                            format!("optional field '{key}' is not present"),
                            span,
                        )),
                        span,
                    );
                }
                let child = state.resolve_speculative(slot.value);
                let def_origin = state.closed_def_origins.get(&base_vid).copied();
                if let Some(res_def) = def_origin {
                    state.active_def_lookups.push(res_def);
                }
                eval_vertex_with_policies(
                    child,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
                if def_origin.is_some() {
                    state.active_def_lookups.pop();
                }
                return child;
            }
            state.arena.alloc_val(
                VertexValue::Bottom(BottomPayload::optional_miss(
                    format!("undefined field '{key}'"),
                    span,
                )),
                span,
            )
        }
        VertexValue::List(list) => {
            let VertexValue::Int {
                concrete: Some(idx_int),
                ..
            } = ival
            else {
                return if is_incomplete_value(&ival) {
                    state.arena.alloc_val(
                        VertexValue::bottom(BottomKind::Incomplete, "incomplete list index", span),
                        span,
                    )
                } else {
                    state.arena.alloc_val(
                        VertexValue::bottom(
                            BottomKind::EvalError,
                            format!("invalid list index of type {}", kind_label(&ival)),
                            span,
                        ),
                        span,
                    )
                };
            };
            let Some(i) = idx_int.to_i64() else {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "list index overflow", span),
                    span,
                );
            };
            if i < 0 {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        format!("invalid negative index {i}"),
                        span,
                    ),
                    span,
                );
            }
            let uidx = i as usize;
            if let Some(&elem) = list.elems.get(uidx) {
                let elem = state.resolve_speculative(elem);
                eval_vertex_with_policies(
                    elem,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
                return elem;
            }
            if list.is_open && list.open_elem.is_some() {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        format!("index {uidx} out of open list fixed prefix"),
                        span,
                    ),
                    span,
                );
            }
            let mut err = BottomPayload::new(
                BottomKind::EvalError,
                format!(
                    "index out of range [{uidx}] with length {}",
                    list.elems.len()
                ),
                state.hir.expr(index).span(),
            );
            let source = state.arena.vertex(base_vid);
            if !source.conjuncts.is_empty() && !source.span.is_dummy() {
                err.context_mut().related.push(source.span);
            }
            state.arena.alloc_val(VertexValue::Bottom(err), span)
        }
        VertexValue::Top
        | VertexValue::Bound(_)
        | VertexValue::Validator(_)
        | VertexValue::Disjunction(_) => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Incomplete, "incomplete index base", span),
            span,
        ),
        other => state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::EvalError,
                format!("cannot index value of type {}", kind_label(&other)),
                span,
            ),
            span,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_slice<R, B, C, CD, DR>(
    base: HirExprId,
    low: Option<HirExprId>,
    high: Option<HirExprId>,
    open_by_default: bool,
    env: EnvId,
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
    let base_vid = eval_expr_with_policies(
        base,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    let base = operand_value(base_vid, &state.arena);
    let len = match base {
        VertexValue::List(list) => list.elems.len(),
        VertexValue::Bytes {
            concrete: Some(bytes),
            ..
        } => bytes.len(),
        VertexValue::Bottom(_) => return base_vid,
        VertexValue::Disjunction(_) => {
            return state.arena.alloc_val(
                VertexValue::bottom(BottomKind::Incomplete, "non-concrete slice subject", span),
                span,
            );
        }
        value => {
            return state.arena.alloc_val(
                VertexValue::bottom(
                    BottomKind::EvalError,
                    format!("cannot slice value of type {}", kind_label(value)),
                    span,
                ),
                span,
            );
        }
    };
    let mut limits = [0, len];
    for (expr, limit) in [low, high].into_iter().zip(&mut limits) {
        let Some(expr) = expr else { continue };
        let index = eval_expr_with_policies(
            expr,
            env,
            CloseMode::Open,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        let operand = operand_value(index, &state.arena);
        match operand {
            VertexValue::Int {
                concrete: Some(n), ..
            } => {
                let Some(value) = n.to_i64().and_then(|v| usize::try_from(v).ok()) else {
                    return state.arena.alloc_val(
                        VertexValue::bottom(
                            BottomKind::EvalError,
                            format!("index {n} out of range"),
                            span,
                        ),
                        span,
                    );
                };
                *limit = value;
            }
            VertexValue::Bottom(_) => return index,
            VertexValue::Int { .. }
            | VertexValue::Top
            | VertexValue::Number { .. }
            | VertexValue::Bound(_)
            | VertexValue::Disjunction(_) => {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::Incomplete, "non-concrete slice index", span),
                    span,
                );
            }
            other => {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        format!(
                            "cannot use {} as type int in slice index",
                            kind_label(other)
                        ),
                        span,
                    ),
                    span,
                );
            }
        }
    }
    let [lo, hi] = limits;
    let result = if lo > hi {
        VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid slice index: {lo} > {hi}"),
            span,
        )
    } else if hi > len {
        VertexValue::bottom(
            BottomKind::EvalError,
            format!("index {hi} out of range"),
            span,
        )
    } else {
        // Look up the operand after evaluating the indices. This keeps byte
        // slices to a single copy, including when the input is a large file.
        match operand_value(base_vid, &state.arena) {
            VertexValue::List(list) if hi <= list.elems.len() => VertexValue::list_val(ListData {
                elems: list.elems[lo..hi].to_vec(),
                is_open: open_by_default,
                can_reopen: open_by_default,
                closed_by_definition: false,
                open_elem: None,
                validators: SmallVec::new(),
            }),
            VertexValue::Bytes {
                concrete: Some(b), ..
            } if hi <= b.len() => VertexValue::bytes(&b[lo..hi]),
            VertexValue::Bottom(b) => VertexValue::Bottom(b.clone()),
            _ => VertexValue::bottom(BottomKind::Incomplete, "non-concrete slice subject", span),
        }
    };
    state.arena.alloc_val(result, span)
}

// Go CUE v0.18 cannot close a two-field JSON cycle when the only
// source of the encoded string is the object being decoded. Check the
// actual binding so independent round trips and shadowed names still work.
fn json_object_feedback<R>(input: VertexId, call: Span, state: &EngineState<'_, R>) -> bool {
    let hir = &state.hir;
    let [source] = state.arena.vertex(input).conjuncts.as_slice() else {
        return false;
    };
    let ConjunctSource::Expr(expr) = source.source else {
        return false;
    };
    let HirExpr::Call { func, args, .. } = *hir.expr(expr) else {
        return false;
    };
    let HirExpr::Selector { base, label, .. } = *hir.expr(func) else {
        return false;
    };
    let HirExpr::Ref {
        reference: ResolvedRef::Import { import_id },
        ..
    } = *hir.expr(base)
    else {
        return false;
    };
    if hir.str(hir.import_by_raw(import_id).import_path) != "encoding/json"
        || hir.interner().resolve(label) != "Marshal"
    {
        return false;
    }
    let &[arg] = hir.expr_list(args) else {
        return false;
    };
    let HirExpr::Ref {
        reference: ResolvedRef::Field { depth, label },
        ..
    } = *hir.expr(arg)
    else {
        return false;
    };
    let Some(parent) =
        walk_env_depth(source.env, depth, &state.arena).and_then(|env| state.arena.env(env).vertex)
    else {
        return false;
    };
    let VertexValue::Struct(fields) = &state.arena.vertex(parent).value else {
        return false;
    };
    let Some(field) = fields.get_field(label) else {
        return false;
    };
    let object = state.arena.vertex(field.value);
    matches!(operand_value(input, &state.arena), VertexValue::String { concrete: Some(json), .. } if json.starts_with('{'))
        && object
            .conjuncts
            .iter()
            .any(|c| matches!(c.source, ConjunctSource::Expr(id) if hir.expr(id).span() == call))
}

#[allow(clippy::too_many_arguments)]
fn eval_call<R, B, C, CD, DR>(
    func: HirExprId,
    args: rscue_core::IdxRange<rscue_hir::HirExprItemId>,
    env: EnvId,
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
    let func_vid = eval_expr_with_policies(
        func,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    let func_val = operand_value(func_vid, &state.arena).clone();
    let arg_exprs: SmallVec<[HirExprId; 4]> = state.hir.expr_list(args).iter().copied().collect();
    let mut arg_vids: SmallVec<[VertexId; 4]> = SmallVec::with_capacity(arg_exprs.len());
    let arg_mode = match func_val {
        VertexValue::Builtin(BuiltinTarget::UniverseFn(
            sym @ (UniverseSymbol::CloseAll | UniverseSymbol::Reclose),
        )) => match crate::engine::closing::argument_mode(sym, &arg_exprs, state.hir) {
            Ok(mode) => mode,
            Err(message) => {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, message, span),
                    span,
                );
            }
        },
        _ => CloseMode::Open,
    };
    for ae in arg_exprs {
        let av = eval_expr_with_policies(
            ae,
            env,
            arg_mode,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        arg_vids.push(av);
    }

    match func_val {
        VertexValue::Bottom(b) => state.arena.alloc_val(VertexValue::Bottom(b), span),
        VertexValue::Builtin(BuiltinTarget::UniverseFn(sym)) => eval_universe_call(
            sym,
            &arg_vids,
            env,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        VertexValue::Builtin(BuiltinTarget::StdlibFn(builtin)) => {
            let qname = builtin.name();
            if state.go_cue_018_compat
                && qname == "encoding/json.Unmarshal"
                && let [input] = arg_vids.as_slice()
                && json_object_feedback(*input, span, state)
            {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        "non-concrete value in encoding/json.Unmarshal",
                        span,
                    ),
                    span,
                );
            }
            if builtin.mode() == BuiltinMode::Validator
                && matches!(arg_vids.len(), 1 | 2)
                && let Some(mode) = crate::engine::document::Mode::for_builtin(qname)
            {
                return crate::engine::document::apply(
                    mode,
                    &arg_vids,
                    span,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }
            let is_sorted = qname == "list.IsSorted";
            if (is_sorted && matches!(arg_vids.len(), 1 | 2)
                || matches!(qname, "list.Sort" | "list.SortStable") && arg_vids.len() == 2)
                && let Some(&comparator) = arg_vids.last()
                && !has_builtin_cmp_attr(&state.arena.vertex(comparator).value)
            {
                return crate::engine::comparator::apply(
                    is_sorted,
                    (arg_vids.len() == 2).then_some(arg_vids[0]),
                    comparator,
                    span,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }

            // A schema argument needs its declaration sites. Materializing it
            // here would erase references, defaults, and recursive definitions.
            let schema_sources = if qname == "encoding/openapi.MarshalSchema"
                && builtin.mode() == BuiltinMode::Special
                && let [_, schema] = arg_vids.as_slice()
                && let Some(map) = state.sources
                && let VertexValue::Struct(st) = &state.arena.vertex(*schema).value
                && !st.origin_structs.is_empty()
            {
                st.origin_structs
                    .iter()
                    .map(|&id| {
                        let span = state.hir.hir_struct(id).span;
                        map.dyn_file(span.file).map(|file| (span, file.source()))
                    })
                    .collect::<Option<SmallVec<[_; 1]>>>()
            } else {
                None
            };
            let materialized = if schema_sources.is_some() {
                &arg_vids[..1]
            } else {
                &arg_vids[..]
            };
            for &av in materialized {
                materialize_vertex_with_policies(
                    av,
                    0,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }

            let call_res = if let Some(sources) = schema_sources {
                let config =
                    ArenaView::from_vertex(arg_vids[0], &state.arena, state.hir.interner());
                rscue_stdlib::pkg::encoding_openapi::marshal_source(&config, sources)
            } else {
                let views: SmallVec<[ArenaView<'_>; 4]> = arg_vids
                    .iter()
                    .map(|&av| ArenaView::from_vertex(av, &state.arena, state.hir.interner()))
                    .collect();
                let refs: SmallVec<[&dyn rscue_core::ValueView; 4]> = views
                    .iter()
                    .map(|v| v as &dyn rscue_core::ValueView)
                    .collect();
                builtin.call(&refs)
            };

            match call_res {
                Ok(mv) => {
                    let vv = materialized_to_vertex_value(
                        mv,
                        &mut state.arena,
                        state.hir.interner_mut(),
                        span,
                    );
                    state.arena.alloc_val(vv, span)
                }
                Err(e) => {
                    state
                        .arena
                        .alloc_val(VertexValue::bottom(e.kind, e.message, span), span)
                }
            }
        }
        // The enclosing schema can acquire a function on a later
        // unification. A concrete non-function still fails immediately.
        VertexValue::Top | VertexValue::Disjunction(_) => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Incomplete, "incomplete function", span),
            span,
        ),
        other => state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::EvalError,
                format!("cannot call non-function of type {}", kind_label(&other)),
                span,
            ),
            span,
        ),
    }
}

fn has_builtin_cmp_attr(val: &VertexValue) -> bool {
    if let VertexValue::Struct(st) = val {
        st.attrs.iter().any(|a| a.name == "rscue_cmp")
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_universe_call<R, B, C, CD, DR>(
    sym: UniverseSymbol,
    arg_vids: &[VertexId],
    env: EnvId,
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
    match sym {
        UniverseSymbol::MatchN | UniverseSymbol::MatchIf => {
            let source = state.sources.and_then(|map| map.dyn_slice(span));
            let val = crate::schema_match::constraint(sym, arg_vids, &state.arena, span, source);
            state.arena.alloc_val(val, span)
        }
        UniverseSymbol::Close | UniverseSymbol::CloseAll | UniverseSymbol::Reclose => {
            if arg_vids.len() != 1 {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "close expects 1 argument", span),
                    span,
                );
            }
            let target = arg_vids[0];
            eval_vertex_with_policies(
                target,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let mut val = state.arena.vertex(target).value.clone();
            if let VertexValue::Bottom(b) = val {
                return state.arena.alloc_val(VertexValue::Bottom(b), span);
            }
            let close = |value: &mut VertexValue, arena: &mut EvalArena| {
                if !crate::engine::closing::restore_children(sym, value, arena, state.hir) {
                    return;
                }
                closedness.apply_close(value, arena, span);
                // A refinement in the same conjunction must see the fields
                // introduced by close(). Its own allowed set stays intact.
                if let VertexValue::Struct(st) = value
                    && !st.has_ellipsis
                    && let Some(cs) = Arc::make_mut(st).closed_sets.last_mut()
                    && cs.span == span
                    && cs.conjunct_env.is_none()
                {
                    cs.conjunct_env = Some(env);
                }
            };
            if let VertexValue::Disjunction(choices) = val {
                // Close each evaluated alternative independently, retaining
                // the choices and their defaults for future unification.
                let mut closed = Vec::with_capacity(choices.variants.len());
                for branch in &choices.variants {
                    let mut value = state.arena.vertex(branch.vertex).value.clone();
                    close(&mut value, &mut state.arena);
                    closed.push((branch.is_default, state.arena.alloc_val(value, span)));
                }
                val = default_resolver.normalize_disjunction_with_hir(
                    closed,
                    choices.has_marked_default,
                    &mut state.arena,
                    state.hir,
                    span,
                );
            } else {
                close(&mut val, &mut state.arena);
            }
            state.arena.alloc_val(val, span)
        }
        UniverseSymbol::And => {
            if arg_vids.len() != 1 {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "and expects 1 list argument", span),
                    span,
                );
            }
            let list_val = operand_value(arg_vids[0], &state.arena).clone();
            if let VertexValue::Bottom(b) = list_val {
                return state.arena.alloc_val(VertexValue::Bottom(b), span);
            }
            let VertexValue::List(list) = list_val else {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        "and expects a closed list argument",
                        span,
                    ),
                    span,
                );
            };
            if list.is_open && list.open_elem.is_some() {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::Incomplete, "and requires a closed list", span),
                    span,
                );
            }
            if list.elems.is_empty() {
                return state.arena.alloc_val(VertexValue::Top, span);
            }
            let mut acc = list.elems[0];
            eval_vertex_with_policies(
                acc,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            for &eid in &list.elems[1..] {
                acc = unify_vertices_with_policies(
                    acc,
                    eid,
                    span,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }
            materialize_vertex_with_policies(
                acc,
                0,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            acc
        }
        UniverseSymbol::Or => {
            if arg_vids.len() != 1 {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "or expects 1 list argument", span),
                    span,
                );
            }
            let list_val = operand_value(arg_vids[0], &state.arena).clone();
            if let VertexValue::Bottom(b) = list_val {
                return state.arena.alloc_val(VertexValue::Bottom(b), span);
            }
            let VertexValue::List(list) = list_val else {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        "or expects a closed list argument",
                        span,
                    ),
                    span,
                );
            };
            if list.is_open && list.open_elem.is_some() {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::Incomplete, "or requires a closed list", span),
                    span,
                );
            }
            if list.elems.is_empty() {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::Incomplete, "empty list in call to or", span),
                    span,
                );
            }
            for &v in &list.elems {
                materialize_regular_for_disjunction(
                    v,
                    0,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }
            let branches: Vec<(bool, VertexId)> =
                list.elems.iter().copied().map(|v| (false, v)).collect();
            let norm = default_resolver.normalize_disjunction_with_hir(
                branches,
                false,
                &mut state.arena,
                state.hir,
                span,
            );
            state.arena.alloc_val(norm, span)
        }
        UniverseSymbol::Error => {
            if arg_vids.len() != 1 {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::EvalError, "error expects 1 argument", span),
                    span,
                );
            }
            let msg_val = operand_value(arg_vids[0], &state.arena);
            match msg_val {
                VertexValue::String {
                    concrete: Some(msg),
                    ..
                } => state
                    .arena
                    .alloc_val(VertexValue::Bottom(BottomPayload::custom(msg.clone(), span)), span),
                VertexValue::Bottom(b) => state.arena.alloc_val(VertexValue::Bottom(b.clone()), span),
                other if is_incomplete_value(other) => state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        "incomplete message in call to error",
                        span,
                    ),
                    span,
                ),
                other => state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        format!("error argument must be string, got {}", kind_label(other)),
                        span,
                    ),
                    span,
                ),
            }
        }
        _ => {
            if sym == UniverseSymbol::Len
                && let [subject] = arg_vids
            {
                if let Some(error) = state.observe_length(*subject, env, span) {
                    return state.arena.alloc_val(VertexValue::Bottom(error), span);
                }
                // Avoid building an owned view of every child (including the
                // active field itself) just to count visible fields or items.
                let count = match operand_value(*subject, &state.arena) {
                    VertexValue::Struct(st) => Some(
                        st.fields
                            .iter()
                            .filter(|f| {
                                f.label.is_regular() && f.constraint == FieldConstraint::None
                            })
                            .count(),
                    ),
                    VertexValue::List(list) => Some(list.elems.len()),
                    _ => None,
                };
                if let Some(count) = count {
                    return state
                        .arena
                        .alloc_val(VertexValue::int(CueInt::from(count as u64)), span);
                }
            }
            let Some(builtin) = state.stdlib.lookup_builtin("", sym.canonical_name()) else {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        format!("missing universe builtin '{}'", sym.canonical_name()),
                        span,
                    ),
                    span,
                );
            };
            let call_res = {
                let views: Vec<ArenaView<'_>> = arg_vids
                    .iter()
                    .map(|&av| ArenaView::from_vertex(av, &state.arena, state.hir.interner()))
                    .collect();
                let refs: Vec<&dyn rscue_core::ValueView> = views
                    .iter()
                    .map(|v| v as &dyn rscue_core::ValueView)
                    .collect();
                builtin.call(&refs)
            };
            match call_res {
                Ok(mv) => {
                    let vv = materialized_to_vertex_value(
                        mv,
                        &mut state.arena,
                        state.hir.interner_mut(),
                        span,
                    );
                    state.arena.alloc_val(vv, span)
                }
                Err(e) => state
                    .arena
                    .alloc_val(VertexValue::bottom(e.kind, e.message, span), span),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_unary<R, B, C, CD, DR>(
    op: HirUnaryOp,
    expr: HirExprId,
    env: EnvId,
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
    let inner_vid = eval_expr_with_policies(
        expr,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    let inner = operand_value(inner_vid, &state.arena).clone();
    if let VertexValue::Bottom(b) = inner {
        return state.arena.alloc_val(VertexValue::Bottom(b), span);
    }

    if let Some(ty) = state.hir.expr(expr).fixed_type() {
        let op = match op {
            HirUnaryOp::Plus => "+",
            HirUnaryOp::Neg => "-",
            HirUnaryOp::Not => "!",
        };
        let operand = state.hir.expr(expr).span();
        return state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::EvalError,
                format!(
                    "invalid operand {} ('{op}' requires concrete value)",
                    ty.canonical_name()
                ),
                operand,
            ),
            operand,
        );
    }
    let res = match op {
        HirUnaryOp::Plus => match inner {
            VertexValue::Int {
                concrete: Some(i), ..
            } => VertexValue::int(i),
            VertexValue::Float {
                concrete: Some(f), ..
            } => VertexValue::float(f),
            other if is_incomplete_value(&other) => {
                VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for unary +", span)
            }
            other => VertexValue::bottom(
                BottomKind::EvalError,
                format!("cannot apply unary '+' to {}", kind_label(&other)),
                span,
            ),
        },
        HirUnaryOp::Neg => match inner {
            VertexValue::Int {
                concrete: Some(i), ..
            } => VertexValue::int(i.checked_neg()),
            VertexValue::Float {
                concrete: Some(f), ..
            } => VertexValue::float(f.neg_float()),
            other if is_incomplete_value(&other) => {
                VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for unary -", span)
            }
            other => VertexValue::bottom(
                BottomKind::EvalError,
                format!("cannot apply unary '-' to {}", kind_label(&other)),
                span,
            ),
        },
        HirUnaryOp::Not => match inner {
            VertexValue::Bool(Some(b)) => VertexValue::Bool(Some(!b)),
            other if is_incomplete_value(&other) => {
                VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for '!'", span)
            }
            other => VertexValue::bottom(
                BottomKind::EvalError,
                format!("cannot apply '!' to {}", kind_label(&other)),
                span,
            ),
        },
    };
    state.arena.alloc_val(res, span)
}

#[allow(clippy::too_many_arguments)]
fn eval_bound<R, B, C, CD, DR>(
    op: BoundOp,
    expr: HirExprId,
    env: EnvId,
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
    let rhs_vid = eval_expr_with_policies(
        expr,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    // Comparisons need concrete regular children, including for a bare bound
    // which is later frozen and reused by a validator.
    if matches!(op, BoundOp::Eq | BoundOp::Ne)
        && matches!(
            state.arena.vertex(rhs_vid).value,
            VertexValue::Struct(_) | VertexValue::List(_)
        )
    {
        materialize_regular_for_disjunction(
            rhs_vid,
            0,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
    }
    let rhs_val = operand_value(rhs_vid, &state.arena).clone();
    if let VertexValue::Bottom(b) = rhs_val {
        return state.arena.alloc_val(VertexValue::Bottom(b), span);
    }

    if let Some(br) = BoundRhs::from_value(&rhs_val, Some(rhs_vid)) {
        if matches!(op, BoundOp::Match | BoundOp::NotMatch) {
            let BoundRhs::String(ref pat) = br else {
                return state.arena.alloc_val(
                    VertexValue::bottom(
                        BottomKind::EvalError,
                        format!("regex bound {op} requires string operand"),
                        span,
                    ),
                    span,
                );
            };
            if let Err(e) = state.arena.regex_cache.validate(pat) {
                return state
                    .arena
                    .alloc_val(VertexValue::bottom(BottomKind::EvalError, e, span), span);
            }
        }
        let mut constraints = SmallVec::new();
        constraints.push(BoundConstraint {
            op,
            rhs: br,
            span,
        });
        return state.arena.alloc_val(
            VertexValue::bound_val(BoundData {
                constraints,
                validators: SmallVec::new(),
            }),
            span,
        );
    }

    if is_incomplete_value(&rhs_val) {
        if state.hir.expr(expr).fixed_type().is_some() {
            return state.arena.alloc_val(
                VertexValue::bottom(
                    BottomKind::EvalError,
                    "bound has fixed non-concrete value",
                    span,
                ),
                span,
            );
        }
        return state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::Incomplete,
                format!("incomplete operand for bound {op}"),
                span,
            ),
            span,
        );
    }

    state.arena.alloc_val(
        VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid operand of type {} for bound {op}", kind_label(&rhs_val)),
            span,
        ),
        span,
    )
}

#[inline]
fn operand_value(id: VertexId, arena: &EvalArena) -> &VertexValue {
    unwrap_operand(&arena.vertex(id).value, arena)
}

#[allow(clippy::too_many_arguments)]
fn eval_binary<R, B, C, CD, DR>(
    expr_id: HirExprId,
    op: HirBinaryOp,
    lhs: HirExprId,
    rhs: HirExprId,
    env: EnvId,
    close_mode: CloseMode,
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
    if op == HirBinaryOp::And {
        let mut recipes = Vec::new();
        let mut extra = Vec::new();
        let operands: &[HirExprId] = if matches!(close_mode, CloseMode::RecursiveClosed { .. }) {
            &[expr_id]
        } else {
            &[lhs, rhs]
        };
        let has_schema = operands.len() > 1
            && operands
                .iter()
                .any(|&id| crate::engine::is_definition_reference(id, state.hir));
        if operands.iter().all(|&operand| {
            crate::engine::try_collect_struct_recipes(
                has_schema,
                operand,
                env,
                close_mode,
                &mut recipes,
                &mut extra,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            )
        }) && !recipes.is_empty()
            && extra.iter().all(|&ev| {
                matches!(
                    &state.arena.vertex(ev).value,
                    VertexValue::Top | VertexValue::Struct(_)
                )
            })
        {
            let vid = state.arena.alloc_vertex(Vertex::new(span));
            state.arena.vertex_mut(vid).is_explicit_unify = true;
            crate::engine::eval_struct_recipes_with_caller_env(
                vid,
                &recipes,
                &extra,
                Some(env),
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            return vid;
        }

        let child_and_cm = match close_mode {
            CloseMode::InheritedClosed {
                allow_embedding_siblings,
            } => CloseMode::InheritedChildren {
                allow_embedding_siblings,
            },
            other => other,
        };
        let lv = eval_expr_with_policies(
            lhs,
            env,
            child_and_cm,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        let rv = eval_expr_with_policies(
            rhs,
            env,
            child_and_cm,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        let lval = state.arena.vertex(lv).value.clone();
        let rval = state.arena.vertex(rv).value.clone();
        if matches!(
            (&lval, &rval),
            (VertexValue::Struct(_), VertexValue::Disjunction(_))
                | (VertexValue::Disjunction(_), VertexValue::Struct(_))
        ) && let Some(reused) = try_fast_reuse_pure_def(
            lv,
            rv,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ) {
            if !close_mode.is_inherited_closed() {
                return reused;
            }
            let mut val = state.arena.vertex(reused).value.clone();
            let origins = state.arena.vertex(reused).origin_structs.clone();
            apply_inherited_closed_to_value(&mut val, env, span, &mut state.arena);
            let out_vid = state.arena.alloc_val(val, span);
            state.arena.vertex_mut(out_vid).origin_structs = origins;
            return out_vid;
        }
        let mut unified = call_unifier(
            &lval,
            &rval,
            Some(lv),
            Some(rv),
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        if close_mode.is_inherited_closed() {
            apply_inherited_closed_to_value(&mut unified, env, span, &mut state.arena);
        }
        let origins = match &unified {
            VertexValue::Struct(st) => Some(st.origin_structs.clone()),
            _ => None,
        };
        let out_vid = state.arena.alloc_val(unified, span);
        if let Some(os) = origins {
            state.arena.vertex_mut(out_vid).origin_structs = os;
        }
        return out_vid;
    }

    let lhs_is_bottom_lit = matches!(state.hir.expr(lhs), HirExpr::Bottom(_));
    let rhs_is_bottom_lit = matches!(state.hir.expr(rhs), HirExpr::Bottom(_));
    if matches!(op, HirBinaryOp::Eq | HirBinaryOp::Ne) && (lhs_is_bottom_lit || rhs_is_bottom_lit) {
        if lhs_is_bottom_lit && rhs_is_bottom_lit {
            return state
                .arena
                .alloc_val(VertexValue::Bool(Some(op == HirBinaryOp::Eq)), span);
        }
        let target_expr = if rhs_is_bottom_lit { lhs } else { rhs };
        let tv = eval_expr_with_policies(
            target_expr,
            env,
            CloseMode::Open,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        materialize_vertex_with_policies(
            tv,
            0,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        if state.eval_depth > 1
            && let Some(cyc) = extract_first_cycle_bottom(&state.arena.vertex(tv).value, &state.arena)
        {
            return state.arena.alloc_val(VertexValue::Bottom(cyc), span);
        }
        let is_bot = state.arena.vertex(tv).is_required_field
            || is_bottom_for_eq(&state.arena.vertex(tv).value, &state.arena);
        let res = if op == HirBinaryOp::Eq {
            is_bot
        } else {
            !is_bot
        };
        return state.arena.alloc_val(VertexValue::Bool(Some(res)), span);
    }

    let lv = eval_expr_with_policies(
        lhs,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    let rv = eval_expr_with_policies(
        rhs,
        env,
        CloseMode::Open,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );

    let lval = operand_value(lv, &state.arena).clone();
    let rval = operand_value(rv, &state.arena).clone();

    // A reference cycle may reach the same value through several
    // operands. Label the edge read here without changing the shared node.
    let at_operand = |mut bottom: BottomPayload, expr| {
        if bottom.kind == BottomKind::Cycle
            && let HirExpr::Ref {
                reference: ResolvedRef::Field { label, .. },
                ..
            }
            | HirExpr::Selector { label, .. } = state.hir.expr(expr)
        {
            bottom.message = format!("cycle with field: {}", state.hir.label(*label));
            bottom.span = state.hir.expr(expr).span();
        }
        VertexValue::Bottom(bottom)
    };
    if let VertexValue::Bottom(b) = lval {
        return state.arena.alloc_val(at_operand(b, lhs), span);
    }
    if let VertexValue::Bottom(b) = rval {
        return state.arena.alloc_val(at_operand(b, rhs), span);
    }

    // List literals contain lazy element vertices. Force them before
    // distinguishing a deferred constraint from removed list arithmetic.
    if matches!(op, HirBinaryOp::Eq | HirBinaryOp::Ne)
        || matches!(op, HirBinaryOp::Add | HirBinaryOp::Mul)
            && (matches!(lval, VertexValue::List(_)) || matches!(rval, VertexValue::List(_)))
    {
        for (id, value) in [(lv, &lval), (rv, &rval)] {
            if matches!(value, VertexValue::Struct(_) | VertexValue::List(_)) {
                materialize_vertex_with_policies(
                    id,
                    0,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }
        }
    }
    let ops = CueNumericOps::default();
    let res = match op {
        HirBinaryOp::And => unreachable!(),
        HirBinaryOp::LogAnd => match (&lval, &rval) {
            (VertexValue::Bool(Some(a)), VertexValue::Bool(Some(b))) => {
                VertexValue::Bool(Some(*a && *b))
            }
            (VertexValue::Bool(Some(false)), other) | (other, VertexValue::Bool(Some(false)))
                if matches!(other, VertexValue::Bool(None) | VertexValue::Top) =>
            {
                VertexValue::Bool(Some(false))
            }
            _ if is_incomplete_value(&lval) || is_incomplete_value(&rval) => VertexValue::bottom(
                BottomKind::Incomplete,
                "incomplete operand for '&&'",
                span,
            ),
            _ => VertexValue::bottom(
                BottomKind::EvalError,
                format!(
                    "invalid operands {} and {} for '&&'",
                    kind_label(&lval),
                    kind_label(&rval)
                ),
                span,
            ),
        },
        HirBinaryOp::LogOr => match (&lval, &rval) {
            (VertexValue::Bool(Some(a)), VertexValue::Bool(Some(b))) => {
                VertexValue::Bool(Some(*a || *b))
            }
            (VertexValue::Bool(Some(true)), other) | (other, VertexValue::Bool(Some(true)))
                if matches!(other, VertexValue::Bool(None) | VertexValue::Top) =>
            {
                VertexValue::Bool(Some(true))
            }
            _ if is_incomplete_value(&lval) || is_incomplete_value(&rval) => VertexValue::bottom(
                BottomKind::Incomplete,
                "incomplete operand for '||'",
                span,
            ),
            _ => VertexValue::bottom(
                BottomKind::EvalError,
                format!(
                    "invalid operands {} and {} for '||'",
                    kind_label(&lval),
                    kind_label(&rval)
                ),
                span,
            ),
        },
        HirBinaryOp::Eq | HirBinaryOp::Ne => {
            let lf = operand_value(lv, &state.arena);
            let rf = operand_value(rv, &state.arena);
            match vertex_values_structurally_equal(lf, rf, &state.arena, &ops) {
                Some(eq) => VertexValue::Bool(Some(if op == HirBinaryOp::Eq { eq } else { !eq })),
                None => {
                    let operand = if is_incomplete_value(lf) { lf } else { rf };
                    let operator = if op == HirBinaryOp::Eq { "==" } else { "!=" };
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        format!(
                            "non-concrete value {} in operand to {operator}",
                            kind_label(operand)
                        ),
                        span,
                    )
                }
            }
        }
        HirBinaryOp::Lt | HirBinaryOp::Le | HirBinaryOp::Gt | HirBinaryOp::Ge => {
            let bop = match op {
                HirBinaryOp::Lt => BoundOp::Lt,
                HirBinaryOp::Le => BoundOp::Le,
                HirBinaryOp::Gt => BoundOp::Gt,
                HirBinaryOp::Ge => BoundOp::Ge,
                _ => unreachable!(),
            };
            compare_ordered(bop, &lval, &rval, &ops, span)
        }
        HirBinaryOp::Match | HirBinaryOp::NotMatch => {
            let want_match = op == HirBinaryOp::Match;
            match (&lval, &rval) {
                (
                    VertexValue::String {
                        concrete: Some(s), ..
                    },
                    VertexValue::String {
                        concrete: Some(pat),
                        ..
                    },
                ) => match state.arena.regex_cache.is_match(pat, s) {
                    Ok(m) => VertexValue::Bool(Some(if want_match { m } else { !m })),
                    Err(e) => VertexValue::bottom(BottomKind::EvalError, e, span),
                },
                _ if is_incomplete_value(&lval) || is_incomplete_value(&rval) => {
                    VertexValue::bottom(
                        BottomKind::Incomplete,
                        "incomplete operand for regex match",
                        span,
                    )
                }
                _ => VertexValue::bottom(
                    BottomKind::EvalError,
                    format!(
                        "invalid operands {} and {} for regex match",
                        kind_label(&lval),
                        kind_label(&rval)
                    ),
                    span,
                ),
            }
        }
        HirBinaryOp::Add
            if matches!((&lval, &rval), (VertexValue::List(_), VertexValue::List(_))) =>
        {
            list_arithmetic(op, &lval, &rval, span, &state.arena, state.hir.interner())
        }
        HirBinaryOp::Mul
            if matches!(
                (&lval, &rval),
                (
                    VertexValue::List(_),
                    VertexValue::Int {
                        concrete: Some(_),
                        ..
                    }
                ) | (
                    VertexValue::Int {
                        concrete: Some(_),
                        ..
                    },
                    VertexValue::List(_)
                )
            ) =>
        {
            list_arithmetic(op, &lval, &rval, span, &state.arena, state.hir.interner())
        }
        HirBinaryOp::Add => eval_add(&lval, &rval, &ops, span),
        HirBinaryOp::Sub => eval_sub(&lval, &rval, &ops, span),
        HirBinaryOp::Mul => eval_mul(&lval, &rval, &ops, span),
        HirBinaryOp::Div => eval_div(&lval, &rval, &ops, span),
    };
    // Enforce the decimal context at the operation that produced the
    // value, before a later operation can hide overflow or grow it further.
    let in_range = match &res {
        VertexValue::Int {
            concrete: Some(n), ..
        } => n.in_cue_decimal_range(),
        VertexValue::Float {
            concrete: Some(n), ..
        } => n.in_cue_decimal_range(),
        _ => true,
    };
    if !in_range {
        return state.arena.alloc_val(
            VertexValue::bottom(
                BottomKind::EvalError,
                "failed arithmetic: exponent out of range",
                span,
            ),
            span,
        );
    }
    state.arena.alloc_val(res, span)
}

/// List arithmetic was retired in CUE v0.11. Incomplete operands remain a
/// deferred constraint, e.g. the fixed Go array form "5 * [int]" in a
/// definition. They must still fail when concrete data is required.
fn list_arithmetic(
    op: HirBinaryOp,
    lhs: &VertexValue,
    rhs: &VertexValue,
    span: Span,
    arena: &EvalArena,
    interner: &rscue_core::FxInterner,
) -> VertexValue {
    for (side, operand) in [("left", lhs), ("right", rhs)] {
        let VertexValue::List(list) = operand else {
            continue;
        };
        for (i, &id) in list.elems.iter().enumerate() {
            let value = operand_value(id, arena);
            if let VertexValue::Bottom(bottom) = value {
                return VertexValue::Bottom(bottom.clone());
            }
            if !value.is_concrete_scalar()
                && !rscue_core::ValueView::is_concrete(&ArenaView::from_value(
                    value, arena, interner,
                ))
            {
                let symbol = if op == HirBinaryOp::Add { "+" } else { "*" };
                return VertexValue::bottom(
                    BottomKind::Incomplete,
                    format!(
                        "invalid {side}-hand value to '{symbol}' (type list): {i}: incomplete value {}",
                        kind_label(value)
                    ),
                    span,
                );
            }
        }
    }
    let (operation, function) = if op == HirBinaryOp::Add {
        ("Addition", "list.Concat")
    } else {
        ("Multiplication", "list.Repeat")
    };
    VertexValue::bottom(
        BottomKind::EvalError,
        format!(
            "{operation} of lists is superseded by {function}; see https://cuelang.org/e/v0.11-list-arithmetic"
        ),
        span,
    )
}

fn is_bottom_for_eq(val: &VertexValue, arena: &EvalArena) -> bool {
    match val {
        VertexValue::Bottom(_) => true,
        VertexValue::Struct(_) | VertexValue::List(_) => has_hard_bottom_recursive(val, arena),
        VertexValue::Disjunction(d) => {
            if let Some(dv) = d.default_vertex {
                is_bottom_for_eq(&arena.vertex(dv).value, arena)
            } else {
                false
            }
        }
        v if is_incomplete_value(v) => true,
        _ => false,
    }
}

fn extract_first_cycle_bottom(val: &VertexValue, arena: &EvalArena) -> Option<BottomPayload> {
    match val {
        VertexValue::Bottom(b) if b.kind == BottomKind::Cycle => Some(b.clone()),
        VertexValue::Struct(st) => {
            if let Some(sc) = &st.embedded_scalar
                && let Some(b) = extract_first_cycle_bottom(sc, arena)
            {
                return Some(b);
            }
            for f in &st.fields {
                if f.constraint == FieldConstraint::Optional {
                    continue;
                }
                if let Some(b) = extract_first_cycle_bottom(&arena.vertex(f.value).value, arena) {
                    return Some(b);
                }
            }
            None
        }
        VertexValue::Disjunction(d) => d
            .default_vertex
            .and_then(|dv| extract_first_cycle_bottom(&arena.vertex(dv).value, arena)),
        _ => None,
    }
}

fn compare_ordered(
    op: BoundOp,
    lhs: &VertexValue,
    rhs: &VertexValue,
    ops: &CueNumericOps,
    span: Span,
) -> VertexValue {
    match (lhs, rhs) {
        (
            VertexValue::Int {
                concrete: Some(ia), ..
            },
            VertexValue::Int {
                concrete: Some(ib), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(op, ia.cmp(ib)))),
        (
            VertexValue::Float {
                concrete: Some(fa), ..
            },
            VertexValue::Float {
                concrete: Some(fb), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(op, fa.cmp(fb)))),
        (
            VertexValue::Int {
                concrete: Some(ia), ..
            },
            VertexValue::Float {
                concrete: Some(fb), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(
            op,
            ops.cmp_num(&CueNumber::Int(ia.clone()), &CueNumber::Float(fb.clone())),
        ))),
        (
            VertexValue::Float {
                concrete: Some(fa), ..
            },
            VertexValue::Int {
                concrete: Some(ib), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(
            op,
            ops.cmp_num(&CueNumber::Float(fa.clone()), &CueNumber::Int(ib.clone())),
        ))),
        (
            VertexValue::String {
                concrete: Some(sa), ..
            },
            VertexValue::String {
                concrete: Some(sb), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(op, sa.cmp(sb)))),
        (
            VertexValue::Bytes {
                concrete: Some(ba), ..
            },
            VertexValue::Bytes {
                concrete: Some(bb), ..
            },
        ) => VertexValue::Bool(Some(ord_matches(op, ba.cmp(bb)))),
        _ if is_incomplete_value(lhs) || is_incomplete_value(rhs) => VertexValue::bottom(
            BottomKind::Incomplete,
            "incomplete operand for comparison",
            span,
        ),
        _ => VertexValue::bottom(
            BottomKind::EvalError,
            format!("cannot compare {} and {}", kind_label(lhs), kind_label(rhs)),
            span,
        ),
    }
}

fn eval_add(
    lhs: &VertexValue,
    rhs: &VertexValue,
    ops: &CueNumericOps,
    span: Span,
) -> VertexValue {
    match (lhs, rhs) {
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => VertexValue::int(a.add_int(b)),
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.add(&CueNumber::Float(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        )
        | (
            VertexValue::Float {
                concrete: Some(b), ..
            },
            VertexValue::Int {
                concrete: Some(a), ..
            },
        ) => match ops.add(&CueNumber::Int(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::String {
                concrete: Some(a), ..
            },
            VertexValue::String {
                concrete: Some(b), ..
            },
        ) => {
            let mut s = String::with_capacity(a.len() + b.len());
            s.push_str(a);
            s.push_str(b);
            VertexValue::string(s)
        }
        (
            VertexValue::Bytes {
                concrete: Some(a), ..
            },
            VertexValue::Bytes {
                concrete: Some(b), ..
            },
        ) => {
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            VertexValue::bytes(out)
        }
        _ if is_incomplete_value(lhs) || is_incomplete_value(rhs) => {
            VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for '+'", span)
        }
        _ => VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid operands {} and {} for '+'", kind_label(lhs), kind_label(rhs)),
            span,
        ),
    }
}

fn eval_sub(
    lhs: &VertexValue,
    rhs: &VertexValue,
    ops: &CueNumericOps,
    span: Span,
) -> VertexValue {
    match (lhs, rhs) {
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => VertexValue::int(a.sub_int(b)),
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.sub(&CueNumber::Float(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.sub(&CueNumber::Int(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => match ops.sub(&CueNumber::Float(a.clone()), &CueNumber::Int(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        _ if is_incomplete_value(lhs) || is_incomplete_value(rhs) => {
            VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for '-'", span)
        }
        _ => VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid operands {} and {} for '-'", kind_label(lhs), kind_label(rhs)),
            span,
        ),
    }
}

fn eval_mul(
    lhs: &VertexValue,
    rhs: &VertexValue,
    ops: &CueNumericOps,
    span: Span,
) -> VertexValue {
    match (lhs, rhs) {
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => VertexValue::int(a.mul_int(b)),
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.mul(&CueNumber::Float(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        )
        | (
            VertexValue::Float {
                concrete: Some(b), ..
            },
            VertexValue::Int {
                concrete: Some(a), ..
            },
        ) => match ops.mul(&CueNumber::Int(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(CueNumber::Float(f)) => VertexValue::float(f),
            Ok(CueNumber::Int(i)) => VertexValue::float(CueFloat::from_cue_int(&i)),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::String {
                concrete: Some(s), ..
            },
            VertexValue::Int {
                concrete: Some(n), ..
            },
        )
        | (
            VertexValue::Int {
                concrete: Some(n), ..
            },
            VertexValue::String {
                concrete: Some(s), ..
            },
        ) => match n.to_i64() {
            Some(c) if (0..=1_000_000).contains(&c) => VertexValue::string(s.repeat(c as usize)),
            _ => VertexValue::bottom(BottomKind::EvalError, "invalid string repeat count", span),
        },
        (
            VertexValue::Bytes {
                concrete: Some(b), ..
            },
            VertexValue::Int {
                concrete: Some(n), ..
            },
        )
        | (
            VertexValue::Int {
                concrete: Some(n), ..
            },
            VertexValue::Bytes {
                concrete: Some(b), ..
            },
        ) => match n.to_i64() {
            Some(c) if (0..=1_000_000).contains(&c) => VertexValue::bytes(b.repeat(c as usize)),
            _ => VertexValue::bottom(BottomKind::EvalError, "invalid bytes repeat count", span),
        },
        _ if is_incomplete_value(lhs) || is_incomplete_value(rhs) => {
            VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for '*'", span)
        }
        _ => VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid operands {} and {} for '*'", kind_label(lhs), kind_label(rhs)),
            span,
        ),
    }
}

fn eval_div(
    lhs: &VertexValue,
    rhs: &VertexValue,
    ops: &CueNumericOps,
    span: Span,
) -> VertexValue {
    match (lhs, rhs) {
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => {
            if b.is_zero() {
                return VertexValue::bottom(BottomKind::EvalError, "division by zero", span);
            }
            if let Ok(rem) = a.rem(b)
                && rem.is_zero()
                && let Ok(q) = a.quo(b)
            {
                return VertexValue::int(q);
            }
            match ops.div_float(&CueNumber::Int(a.clone()), &CueNumber::Int(b.clone())) {
                Ok(f) => VertexValue::float(f),
                Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
            }
        }
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.div_float(&CueNumber::Float(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(f) => VertexValue::float(f),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Int {
                concrete: Some(a), ..
            },
            VertexValue::Float {
                concrete: Some(b), ..
            },
        ) => match ops.div_float(&CueNumber::Int(a.clone()), &CueNumber::Float(b.clone())) {
            Ok(f) => VertexValue::float(f),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        (
            VertexValue::Float {
                concrete: Some(a), ..
            },
            VertexValue::Int {
                concrete: Some(b), ..
            },
        ) => match ops.div_float(&CueNumber::Float(a.clone()), &CueNumber::Int(b.clone())) {
            Ok(f) => VertexValue::float(f),
            Err(e) => VertexValue::bottom(BottomKind::EvalError, e.to_string(), span),
        },
        _ if is_incomplete_value(lhs) || is_incomplete_value(rhs) => {
            VertexValue::bottom(BottomKind::Incomplete, "incomplete operand for '/'", span)
        }
        _ => VertexValue::bottom(
            BottomKind::EvalError,
            format!("invalid operands {} and {} for '/'", kind_label(lhs), kind_label(rhs)),
            span,
        ),
    }
}

// ============================================================================
// Comprehension Expansion
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_comprehension_with_policies<R, B, C, CD, DR>(
    comp_id: HirComprehensionId,
    env: EnvId,
    close_mode: CloseMode,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) -> Result<Vec<VertexId>, BottomPayload>
where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    let raw = expand_comprehension_raw(
        None,
        comp_id,
        env,
        close_mode,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    )?;
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let vid = yield_vertex(item, state);
        eval_vertex_with_policies(
            vid,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        out.push(vid);
    }
    Ok(out)
}

fn yield_vertex<R: StdlibRegistry>(item: CompYield, state: &mut EngineState<'_, R>) -> VertexId {
    match item {
        CompYield::Vertex(vid) => vid,
        CompYield::HirStruct {
            struct_id,
            env: yenv,
            close_mode: ycm,
        } => {
            let st = state.hir.hir_struct(struct_id);
            // An identity comprehension yields an existing value. Replaying its
            // declarations under a fresh literal would split its closed sets.
            if st.decls.len() == 1
                && st.attrs.is_empty()
                && !st.closed_hash
                && let [expr] = state.hir.expr_list(st.embeddings)
                && let HirExpr::Ref {
                    reference: ResolvedRef::Let { depth, slot },
                    ..
                } = state.hir.expr(*expr)
                && let Some(distance) = depth.checked_sub(1)
                && let Some(scope) = walk_env_depth(yenv, distance, &state.arena)
                && let Some((_, SlotSource::Vertex(v))) =
                    state.arena.env(scope).lets.iter().find(|(s, _)| s == slot)
            {
                return *v;
            }
            state.arena.alloc_conjunct(Conjunct {
                env: yenv,
                source: ConjunctSource::Struct(struct_id),
                close_mode: ycm,
                span: st.span,
                caller_env: None,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_comprehension_raw<R, B, C, CD, DR>(
    target: Option<VertexId>,
    comp_id: HirComprehensionId,
    env: EnvId,
    close_mode: CloseMode,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) -> Result<Vec<CompYield>, BottomPayload>
where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    let comp = state.hir.comprehension(comp_id).clone();
    let clause_ids: Vec<_> = state.hir.clause_list(comp.clauses).to_vec();
    let mut yields = Vec::new();
    let mut had_try_miss = false;

    let outer = std::mem::replace(
        &mut state.comprehension_output,
        target.map(|v| (v, comp.body)),
    );
    let result = expand_clauses_rec(
        &clause_ids,
        0,
        comp.body,
        env,
        close_mode,
        false,
        &mut yields,
        &mut had_try_miss,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    state.comprehension_output = outer;
    result?;

    if yields.is_empty()
        && let Some(fb) = comp.fallback
    {
        emit_comp_body(
            fb.body,
            env,
            close_mode,
            false,
            &mut yields,
            &mut had_try_miss,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
    }

    Ok(yields)
}

// Only postpone a comprehension when its input can still acquire a
// suitable type. For example, no refinement of `int` can produce a list.
#[derive(Clone, Copy)]
enum ClauseInput {
    Iteration,
    Condition,
}

impl ClauseInput {
    fn unresolved(self, value: &VertexValue) -> bool {
        use crate::lattice::{BoundDomain, bound_domain};
        use rscue_core::ValueKind;

        let condition = matches!(self, Self::Condition);
        match value {
            VertexValue::Top | VertexValue::Disjunction(_) | VertexValue::Builtin(_) => true,
            VertexValue::Bool(None) => condition,
            VertexValue::Bound(bound) => bound.constraints.iter().all(|c| match bound_domain(c) {
                BoundDomain::Any => true,
                BoundDomain::Bool => condition,
                _ => false,
            }),
            VertexValue::Validator(checks) => {
                checks.iter().all(|check| match check.expected_kind() {
                    ValueKind::Top | ValueKind::Validator => true,
                    ValueKind::Bool => condition,
                    ValueKind::List | ValueKind::Struct => !condition,
                    _ => false,
                })
            }
            _ => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_clauses_rec<R, B, C, CD, DR>(
    clauses: &[rscue_hir::HirClauseId],
    idx: usize,
    body: HirExprId,
    env: EnvId,
    close_mode: CloseMode,
    in_try: bool,
    yields: &mut Vec<CompYield>,
    had_try_miss: &mut bool,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) -> Result<(), BottomPayload>
where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    if idx >= clauses.len() {
        emit_comp_body(
            body,
            env,
            close_mode,
            in_try,
            yields,
            had_try_miss,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        return Ok(());
    }

    let clause = state.hir.clause(clauses[idx]).clone();
    match clause {
        HirClause::For {
            key,
            value,
            source,
            span,
        } => {
            let src_vid = eval_expr_with_policies(
                source,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let src_val = operand_value(src_vid, &state.arena).clone();
            match src_val {
                VertexValue::Bottom(b) => {
                    if in_try && b.optional_miss {
                        *had_try_miss = true;
                        return Ok(());
                    }
                    Err(b)
                }
                VertexValue::List(list) => {
                    for (i, &elem_vid) in list.elems.iter().enumerate() {
                        let mut lets = SmallVec::new();
                        if let Some(kb) = key
                            && !kb.is_blank()
                        {
                            lets.push((kb.slot, SlotSource::Int(CueInt::Small(i as i128))));
                        }
                        if !value.is_blank() {
                            lets.push((value.slot, SlotSource::Vertex(elem_vid)));
                        }
                        let iter_env = state.arena.alloc_env(EnvFrame {
                            kind: ScopeKind::ComprehensionClause,
                            parent: Some(env),
                            vertex: None,
                            pkg_id: state.arena.env(env).pkg_id,
                            eval_pkg: state.arena.env(env).eval_pkg,
                            hir_struct: None,
                            lets,
                            aliases: SmallVec::new(),
                            close_mode,
                            closed_group: state.arena.env(env).closed_group,
                        });
                        expand_clauses_rec(
                            clauses,
                            idx + 1,
                            body,
                            iter_env,
                            close_mode,
                            in_try,
                            yields,
                            had_try_miss,
                            state,
                            unifier,
                            bound_checker,
                            closedness,
                            cycle_detector,
                            default_resolver,
                        )?;
                    }
                    Ok(())
                }
                VertexValue::Struct(st) => {
                    if let Some(reason) = st.pending_error() {
                        return Err(reason);
                    }
                    if let Some(required) = st.fields.iter().find(|slot| {
                        slot.label.is_regular() && slot.constraint == FieldConstraint::Required
                    }) {
                        return Err(BottomPayload::new(
                            BottomKind::Incomplete,
                            format!(
                                "missing required field in for comprehension: {}",
                                state.hir.label(required.label)
                            ),
                            span,
                        ));
                    }
                    state.observe_iteration(src_vid, &st, span);
                    for slot in &st.fields {
                        if !slot.label.is_regular() || slot.constraint == FieldConstraint::Optional
                        {
                            continue;
                        }
                        let mut lets = SmallVec::new();
                        if let Some(kb) = key
                            && !kb.is_blank()
                        {
                            lets.push((
                                kb.slot,
                                SlotSource::String(state.hir.label(slot.label).to_string()),
                            ));
                        }
                        if !value.is_blank() {
                            lets.push((value.slot, SlotSource::Vertex(slot.value)));
                        }
                        let iter_env = state.arena.alloc_env(EnvFrame {
                            kind: ScopeKind::ComprehensionClause,
                            parent: Some(env),
                            vertex: None,
                            pkg_id: state.arena.env(env).pkg_id,
                            eval_pkg: state.arena.env(env).eval_pkg,
                            hir_struct: None,
                            lets,
                            aliases: SmallVec::new(),
                            close_mode,
                            closed_group: state.arena.env(env).closed_group,
                        });
                        expand_clauses_rec(
                            clauses,
                            idx + 1,
                            body,
                            iter_env,
                            close_mode,
                            in_try,
                            yields,
                            had_try_miss,
                            state,
                            unifier,
                            bound_checker,
                            closedness,
                            cycle_detector,
                            default_resolver,
                        )?;
                    }
                    Ok(())
                }
                other if ClauseInput::Iteration.unresolved(&other) => Err(BottomPayload::new(
                    BottomKind::Incomplete,
                    "incomplete source in for clause",
                    span,
                )),
                other => {
                    let location = state.hir.expr(source).span();
                    let name = state
                        .sources
                        .and_then(|map| map.dyn_slice(location))
                        .unwrap_or("value");
                    Err(BottomPayload::new(
                        BottomKind::EvalError,
                        format!(
                            "cannot range over {name} (found {}, want list or struct)",
                            kind_label(&other)
                        ),
                        location,
                    ))
                }
            }
        }
        HirClause::If { cond, span } => {
            let cond_vid = eval_expr_with_policies(
                cond,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let cval = operand_value(cond_vid, &state.arena).clone();
            match cval {
                VertexValue::Bool(Some(true)) => expand_clauses_rec(
                    clauses,
                    idx + 1,
                    body,
                    env,
                    close_mode,
                    in_try,
                    yields,
                    had_try_miss,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                ),
                VertexValue::Bool(Some(false)) => Ok(()),
                VertexValue::Bottom(b) => {
                    if in_try && b.optional_miss {
                        *had_try_miss = true;
                        return Ok(());
                    }
                    Err(b)
                }
                other if ClauseInput::Condition.unresolved(&other) => Err(BottomPayload::new(
                    BottomKind::Incomplete,
                    "incomplete condition in if clause",
                    span,
                )),
                other => Err(BottomPayload::new(
                    BottomKind::EvalError,
                    format!("if condition must be bool, got {}", kind_label(&other)),
                    span,
                )),
            }
        }
        HirClause::Let { binding, value, .. } => {
            let val_vid = eval_expr_with_policies(
                value,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let mut lets = SmallVec::new();
            if !binding.is_blank() {
                lets.push((binding.slot, SlotSource::Vertex(val_vid)));
            }
            let next_env = state.arena.alloc_env(EnvFrame {
                kind: ScopeKind::ComprehensionClause,
                parent: Some(env),
                vertex: None,
                pkg_id: state.arena.env(env).pkg_id,
                eval_pkg: state.arena.env(env).eval_pkg,
                hir_struct: None,
                lets,
                aliases: SmallVec::new(),
                close_mode,
                closed_group: state.arena.env(env).closed_group,
            });
            expand_clauses_rec(
                clauses,
                idx + 1,
                body,
                next_env,
                close_mode,
                in_try,
                yields,
                had_try_miss,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            )
        }
        HirClause::Try {
            binding: Some(b),
            value: Some(expr),
            ..
        } => {
            let val_vid = eval_expr_with_policies(
                expr,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            let val = &state.arena.vertex(val_vid).value;
            if let VertexValue::Bottom(bot) = val {
                if bot.optional_miss || bot.kind.is_incomplete() {
                    *had_try_miss = true;
                    return Ok(());
                }
                return Err(bot.clone());
            }
            let mut lets = SmallVec::new();
            if !b.is_blank() {
                lets.push((b.slot, SlotSource::Vertex(val_vid)));
            }
            let next_env = state.arena.alloc_env(EnvFrame {
                kind: ScopeKind::ComprehensionClause,
                parent: Some(env),
                vertex: None,
                pkg_id: state.arena.env(env).pkg_id,
                eval_pkg: state.arena.env(env).eval_pkg,
                hir_struct: None,
                lets,
                aliases: SmallVec::new(),
                close_mode,
                closed_group: state.arena.env(env).closed_group,
            });
            expand_clauses_rec(
                clauses,
                idx + 1,
                body,
                next_env,
                close_mode,
                true,
                yields,
                had_try_miss,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            )
        }
        HirClause::Try { .. } => expand_clauses_rec(
            clauses,
            idx + 1,
            body,
            env,
            close_mode,
            true,
            yields,
            had_try_miss,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_comp_body<R, B, C, CD, DR>(
    body: HirExprId,
    env: EnvId,
    close_mode: CloseMode,
    in_try: bool,
    yields: &mut Vec<CompYield>,
    had_try_miss: &mut bool,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    if let HirExpr::Struct { struct_id, span } = state.hir.expr(body).clone() {
        if in_try {
            let probe = state.arena.alloc_vertex(Vertex::new(span));
            eval_struct_recipes_with_policies(
                probe,
                &[StructRecipe::new(struct_id, env, close_mode, span)],
                &[],
                span,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            materialize_vertex_with_policies(
                probe,
                0,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if has_optional_miss_recursive(&state.arena.vertex(probe).value, &state.arena) {
                *had_try_miss = true;
                return;
            }
        }
        yields.push(CompYield::HirStruct {
            struct_id,
            env,
            close_mode,
        });
    } else {
        let vid = eval_expr_with_policies(
            body,
            env,
            close_mode,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        if in_try {
            if let VertexValue::Bottom(b) = &state.arena.vertex(vid).value
                && b.optional_miss
            {
                *had_try_miss = true;
                return;
            }
            if has_optional_miss_recursive(&state.arena.vertex(vid).value, &state.arena) {
                *had_try_miss = true;
                return;
            }
        }
        yields.push(CompYield::Vertex(vid));
    }
}

fn has_optional_miss_recursive(val: &VertexValue, arena: &EvalArena) -> bool {
    match val {
        VertexValue::Bottom(b) => b.optional_miss,
        VertexValue::Struct(st) => st.fields.iter().any(|f| {
            f.constraint != FieldConstraint::Optional
                && has_optional_miss_recursive(&arena.vertex(f.value).value, arena)
        }),
        VertexValue::List(l) => l
            .elems
            .iter()
            .any(|&e| has_optional_miss_recursive(&arena.vertex(e).value, arena)),
        _ => false,
    }
}

// ============================================================================
// Deep Materialization (with Cycle & Structural Cycle Guard)
// ============================================================================

// A shared definition can be instantiated by one of its own siblings.
// Make the source available before following references in that instance.
fn references_definition(field: &Vertex, hir: &HirArena) -> bool {
    field.conjuncts.iter().any(|c| {
        matches!(c.source, ConjunctSource::Expr(id) if matches!(hir.expr(id),
            HirExpr::Ref { reference: ResolvedRef::Field {label, ..}, .. } if label.is_definition()))
    })
}

// Install sibling shapes before recursively materializing their children.
// A default can embed a sibling which selects back into the original value.
// A guard in another declaration can also need a fixed field from this one.
fn needs_shape(field: &Vertex, hir: &HirArena) -> bool {
    field.conjuncts.iter().any(|conjunct| {
        let sid = match conjunct.source {
            ConjunctSource::Struct(sid) => sid,
            ConjunctSource::Expr(expr) => match hir.expr(expr) {
                HirExpr::Struct { struct_id, .. } => *struct_id,
                _ => return false,
            },
            _ => return false,
        };
        let st = hir.hir_struct(sid);
        if field.conjuncts.len() > 1 && !st.comprehensions.is_empty() {
            return true;
        }
        let embeddings = st.embeddings;
        hir.expr_list(embeddings).iter().any(|&expr| {
            matches!(
                hir.expr(expr),
                HirExpr::Disjunction {
                    has_defaults: true,
                    ..
                }
            )
        })
    })
}

/// Hold only the child collections across recursive calls that mutate the
/// arena. A list embedded alongside definitions lives inside a struct even
/// though its elements are the public value of that struct.
enum Materialize {
    Struct(Arc<StructData>),
    List(Arc<ListData>),
    Default(Option<VertexId>),
}

impl Materialize {
    fn from_value(value: &VertexValue) -> Self {
        match value {
            VertexValue::Struct(st) => Self::Struct(Arc::clone(st)),
            VertexValue::List(list) => Self::List(Arc::clone(list)),
            VertexValue::Disjunction(d) => Self::Default(d.default_vertex),
            _ => unreachable!(),
        }
    }

    fn children<'a>(
        &'a self,
        definitions_first: bool,
        order: Option<&'a [usize]>,
    ) -> impl Iterator<Item = (VertexId, bool)> + 'a {
        let (fields, elements, default) = match self {
            Self::Struct(st) => {
                let elements = match st.embedded_scalar.as_deref() {
                    Some(VertexValue::List(list)) => list.elems.as_slice(),
                    _ => &[],
                };
                (st.fields.as_slice(), elements, None)
            }
            Self::List(list) => (&[][..], list.elems.as_slice(), None),
            Self::Default(id) => (&[][..], &[][..], *id),
        };
        // Resolve shared definitions before traversing their instances.
        // Branch probes retain their own order for early conflict checks.
        let slots = (0..fields.len()).map(move |i| &fields[order.map_or(i, |o| o[i])]);
        slots
            .clone()
            .filter(move |slot| definitions_first && slot.label.is_definition())
            .chain(slots.filter(move |slot| !definitions_first || !slot.label.is_definition()))
            .filter(|slot| slot.constraint != FieldConstraint::Optional)
            .map(|slot| (slot.value, slot.label.is_regular()))
            .chain(elements.iter().copied().chain(default).map(|id| (id, true)))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_vertex_with_policies<R, B, C, CD, DR>(
    id: VertexId,
    depth: usize,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    if depth > 1024 {
        return;
    }
    let spec_before = state.speculative_hits;
    let can_memo_mat = state.pending_cycle_checks.is_empty()
        && (state.speculative_redirects.is_empty() || spec_before == 0)
        && state.transient_cycles.is_empty()
        && !state.eval_delegations.iter().any(|&(c, p)| c == id || p == id);
    if can_memo_mat {
        let v = state.arena.vertex(id);
        if v.state == EvalState::Evaluated && (v.mat_flags & crate::graph::MAT_FULL) != 0 {
            return;
        }
    }
    eval_vertex_with_policies(
        id,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );

    if !matches!(
        state.arena.vertex(id).value,
        VertexValue::Struct(_) | VertexValue::List(_) | VertexValue::Disjunction(_)
    ) {
        if can_memo_mat
            && state.speculative_hits == spec_before
            && state.transient_cycles.is_empty()
            && state.pending_cycle_checks.is_empty()
            && state.arena.vertex(id).state == EvalState::Evaluated
        {
            let no_hard = !matches!(
                &state.arena.vertex(id).value,
                VertexValue::Bottom(b) if b.is_hard_error()
            );
            let mut flags = crate::graph::MAT_FULL | crate::graph::MAT_REGULAR;
            if no_hard {
                flags |= crate::graph::MAT_NO_HARD_BOTTOM;
            }
            state.arena.vertex_mut(id).mat_flags |= flags;
        }
        return;
    }

    let span = state.arena.vertex(id).span;
    let origin_structs = state.arena.vertex(id).origin_structs.clone();
    let conj_count = state.arena.vertex(id).conjuncts.len();
    let conj_key = if origin_structs.is_empty() {
        0
    } else {
        compute_conjunct_key(&state.arena.vertex(id).conjuncts, state)
    };

    if let Err(cyc) =
        cycle_detector.enter_struct_path_with_key(id, &origin_structs, conj_count, conj_key, span)
    {
        let vm = state.arena.vertex_mut(id);
        vm.value = VertexValue::Bottom(cyc);
        vm.mat_flags = 0;
        return;
    }

    let item = Materialize::from_value(&state.arena.vertex(id).value);
    let mut definitions_first = false;
    if let Materialize::Struct(st) = &item {
        for slot in &st.fields {
            let field = state.arena.vertex(slot.value);
            if slot.constraint == FieldConstraint::Optional || field.state != EvalState::Unstarted {
                continue;
            }
            if !definitions_first
                && slot.label.is_regular()
                && references_definition(field, state.hir)
            {
                definitions_first = true;
            }
            if needs_shape(field, state.hir) {
                eval_vertex_with_policies(
                    slot.value,
                    state,
                    unifier,
                    bound_checker,
                    closedness,
                    cycle_detector,
                    default_resolver,
                );
            }
        }
    }
    let order = match &item {
        Materialize::Struct(st) => siblings::dependency_order(id, st, &state.arena, state.hir),
        _ => None,
    };
    for (child, _) in item.children(definitions_first, order.as_deref()) {
        materialize_vertex_with_policies(
            child,
            depth + 1,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
    }

    cycle_detector.exit_struct_path();
    if can_memo_mat
        && depth < 1024
        && state.speculative_hits == spec_before
        && state.transient_cycles.is_empty()
        && state.pending_cycle_checks.is_empty()
        && state.arena.vertex(id).state == EvalState::Evaluated
    {
        let no_hard =
            !crate::lattice::has_hard_bottom_recursive(&state.arena.vertex(id).value, &state.arena);
        let mut flags = crate::graph::MAT_FULL | crate::graph::MAT_REGULAR;
        if no_hard {
            flags |= crate::graph::MAT_NO_HARD_BOTTOM;
        }
        state.arena.vertex_mut(id).mat_flags |= flags;
    }
}

// A successful alternative suppresses all custom errors. Only when every
// alternative has failed do we need to inspect fields after the first
// conflict. This keeps the normal short-circuit path for recursive schemas.
#[allow(clippy::too_many_arguments)]
pub(crate) fn normalize_checked_disjunction<R, B, C, CD, DR>(
    branches: Vec<(bool, VertexId)>,
    has_defaults: bool,
    span: Span,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) -> VertexValue
where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    if state.hir.uses_error()
        && branches.iter().all(|&(_, vid)| {
            crate::lattice::discarded_branch(&state.arena.vertex(vid).value, &state.arena)
        })
    {
        for &(_, vid) in &branches {
            materialize_vertex_with_policies(
                vid,
                0,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
        }
        let mut pending: Vec<_> = branches.iter().rev().map(|&(_, vid)| vid).collect();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut messages = Vec::new();
        while let Some(vid) = pending.pop() {
            if !seen.insert(vid) {
                continue;
            }
            match &state.arena.vertex(vid).value {
                VertexValue::Bottom(err) if err.is_custom => messages.push(err),
                VertexValue::Struct(st) => pending.extend(
                    st.fields
                        .iter()
                        .rev()
                        .filter(|f| f.constraint != FieldConstraint::Optional)
                        .map(|f| f.value),
                ),
                VertexValue::List(list) => pending.extend(list.elems.iter().rev().copied()),
                _ => {}
            }
        }
        if let Some(first) = messages.first() {
            let text = messages
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            return VertexValue::Bottom(BottomPayload::custom(text, first.span));
        }
    }
    default_resolver.normalize_disjunction_with_hir(
        branches,
        has_defaults,
        &mut state.arena,
        state.hir,
        span,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_regular_for_disjunction<R, B, C, CD, DR>(
    id: VertexId,
    depth: usize,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    let prev_cur = state.current_eval_vertex.take();
    materialize_regular_for_disjunction_inner(
        id,
        depth,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );
    state.current_eval_vertex = prev_cur;
}

#[allow(clippy::too_many_arguments)]
fn materialize_regular_for_disjunction_inner<R, B, C, CD, DR>(
    id: VertexId,
    depth: usize,
    state: &mut EngineState<'_, R>,
    unifier: &dyn Unifier,
    bound_checker: &B,
    closedness: &C,
    cycle_detector: &mut CD,
    default_resolver: &DR,
) where
    R: StdlibRegistry,
    B: BoundChecker,
    C: ClosednessPolicy,
    CD: CycleDetector,
    DR: DefaultResolver,
{
    if depth > 1024 {
        return;
    }
    let spec_before = state.speculative_hits;
    let can_memo_mat = state.pending_cycle_checks.is_empty()
        && (state.speculative_redirects.is_empty() || spec_before == 0)
        && state.transient_cycles.is_empty()
        && !state.eval_delegations.iter().any(|&(c, p)| c == id || p == id);
    if can_memo_mat {
        let v = state.arena.vertex(id);
        if v.state == EvalState::Evaluated && (v.mat_flags & crate::graph::MAT_REGULAR) != 0 {
            return;
        }
    }
    eval_vertex_with_policies(
        id,
        state,
        unifier,
        bound_checker,
        closedness,
        cycle_detector,
        default_resolver,
    );

    if !matches!(
        state.arena.vertex(id).value,
        VertexValue::Struct(_) | VertexValue::List(_)
    ) {
        if can_memo_mat
            && state.speculative_hits == spec_before
            && state.transient_cycles.is_empty()
            && state.pending_cycle_checks.is_empty()
            && state.arena.vertex(id).state == EvalState::Evaluated
        {
            let no_hard = !matches!(
                &state.arena.vertex(id).value,
                VertexValue::Bottom(b) if b.is_hard_error()
            );
            let mut flags = crate::graph::MAT_REGULAR;
            if no_hard {
                flags |= crate::graph::MAT_NO_HARD_BOTTOM;
            }
            state.arena.vertex_mut(id).mat_flags |= flags;
        }
        return;
    }

    let span = state.arena.vertex(id).span;
    let origin_structs = state.arena.vertex(id).origin_structs.clone();
    let conj_count = state.arena.vertex(id).conjuncts.len();
    let conj_key = if origin_structs.is_empty() {
        0
    } else {
        compute_conjunct_key(&state.arena.vertex(id).conjuncts, state)
    };
    if cycle_detector.is_visiting_struct(id) {
        return;
    }
    if let Err(cyc) =
        cycle_detector.enter_struct_path_with_key(id, &origin_structs, conj_count, conj_key, span)
    {
        let vm = state.arena.vertex_mut(id);
        vm.value = VertexValue::Bottom(cyc);
        vm.mat_flags = 0;
        return;
    }

    let mut early_break = false;
    let item = Materialize::from_value(&state.arena.vertex(id).value);
    for (child, regular) in item.children(false, None) {
        if !regular && state.arena.vertex(child).conjuncts.len() < 2 {
            continue;
        }
        materialize_regular_for_disjunction_inner(
            child,
            depth + 1,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        );
        let vertex = state.arena.vertex(child);
        if (vertex.mat_flags & crate::graph::MAT_NO_HARD_BOTTOM) == 0
            && crate::lattice::has_hard_bottom_recursive(&vertex.value, &state.arena)
        {
            early_break = true;
            break;
        }
    }

    cycle_detector.exit_struct_path();
    if can_memo_mat
        && !early_break
        && depth < 1024
        && state.speculative_hits == spec_before
        && state.transient_cycles.is_empty()
        && state.pending_cycle_checks.is_empty()
        && state.arena.vertex(id).state == EvalState::Evaluated
    {
        let no_hard =
            !crate::lattice::has_hard_bottom_recursive(&state.arena.vertex(id).value, &state.arena);
        let mut flags = crate::graph::MAT_REGULAR;
        if no_hard {
            flags |= crate::graph::MAT_NO_HARD_BOTTOM;
        }
        state.arena.vertex_mut(id).mat_flags |= flags;
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

pub(crate) fn scope_contains_vertex(env: EnvId, vertex: VertexId, arena: &EvalArena) -> bool {
    let mut current = Some(env);
    while let Some(id) = current {
        let frame = arena.env(id);
        if frame.vertex == Some(vertex) {
            return true;
        }
        current = frame.parent;
    }
    false
}

/// Comprehension bindings and aliases introduce names without changing self.
pub(crate) fn enclosing_value(mut env: EnvId, arena: &EvalArena) -> Option<VertexId> {
    loop {
        let frame = arena.env(env);
        if matches!(
            frame.kind,
            ScopeKind::Struct | ScopeKind::List | ScopeKind::PackageRoot
        ) {
            return frame.vertex;
        }
        env = frame.parent?;
    }
}

#[inline]
pub(crate) fn walk_env_depth(mut env: EnvId, depth: u16, arena: &EvalArena) -> Option<EnvId> {
    let mut remaining = depth;
    loop {
        let frame = arena.env(env);
        if frame.kind != ScopeKind::List {
            if remaining == 0 {
                return Some(env);
            }
            remaining -= 1;
        }
        env = frame.parent?;
    }
}

#[inline]
pub(crate) fn current_allow_siblings<R>(mut env: EnvId, state: &EngineState<'_, R>) -> bool {
    loop {
        let frame = state.arena.env(env);
        if let Some(ep) = frame.eval_pkg {
            return state.packages[ep].allow_embedding_siblings;
        }
        let Some(p) = frame.parent else {
            return true;
        };
        env = p;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_let_slot<R, B, C, CD, DR>(
    env: EnvId,
    slot: u32,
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
    let src = state
        .arena
        .env(env)
        .lets
        .iter()
        .find_map(|(s, src)| (*s == slot).then(|| src.clone()));
    match src {
        Some(SlotSource::Vertex(vid)) => {
            if state.arena.env(env).kind == ScopeKind::ComprehensionClause
                && state.arena.vertex(vid).state == EvalState::Evaluating
                && cycle_detector.is_evaluating(vid)
            {
                return state.arena.alloc_val(
                    VertexValue::bottom(BottomKind::StructuralCycle, "structural cycle", span),
                    span,
                );
            }
            eval_vertex_with_policies(
                vid,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            vid
        }
        Some(SlotSource::String(s)) => state.arena.alloc_val(VertexValue::string(s), span),
        Some(SlotSource::Int(i)) => state.arena.alloc_val(VertexValue::int(i), span),
        Some(SlotSource::LetExpr {
            cached: Some(cid), ..
        }) => {
            eval_vertex_with_policies(
                cid,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            cid
        }
        Some(SlotSource::LetExpr {
            cached: None,
            evaluating: true,
            ..
        }) => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Cycle, "cycle in let binding", span),
            span,
        ),
        Some(SlotSource::LetExpr {
            expr,
            cached: None,
            evaluating: false,
        }) => {
            if let Some(SlotSource::LetExpr { evaluating, .. }) =
                state.arena.env_mut(env).find_let_mut(slot)
            {
                *evaluating = true;
            }
            let vid = eval_expr_with_policies(
                expr,
                env,
                CloseMode::Open,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if let Some(SlotSource::LetExpr {
                cached,
                evaluating,
                ..
            }) = state.arena.env_mut(env).find_let_mut(slot)
            {
                *evaluating = false;
                *cached = Some(vid);
            }
            vid
        }
        _ => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Incomplete, "unbound let slot", span),
            span,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn lookup_alias_slot<R, B, C, CD, DR>(
    env: EnvId,
    slot: u32,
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
    let src = state
        .arena
        .env(env)
        .aliases
        .iter()
        .find_map(|(s, src)| (*s == slot).then(|| src.clone()));
    match src {
        Some(SlotSource::Vertex(vid)) => {
            eval_vertex_with_policies(
                vid,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            vid
        }
        Some(SlotSource::String(s)) => state.arena.alloc_val(VertexValue::string(s), span),
        Some(SlotSource::Int(i)) => state.arena.alloc_val(VertexValue::int(i), span),
        Some(SlotSource::FieldLabel(s)) => state.arena.alloc_val(VertexValue::string(s), span),
        Some(SlotSource::FieldValue {
            struct_vertex,
            label,
        }) => eval_struct_field_lookup(
            struct_vertex,
            label,
            false,
            span,
            state,
            unifier,
            bound_checker,
            closedness,
            cycle_detector,
            default_resolver,
        ),
        Some(SlotSource::DynamicAlias {
            struct_vertex,
            dyn_idx,
            is_label,
        }) => {
            eval_vertex_with_policies(
                struct_vertex,
                state,
                unifier,
                bound_checker,
                closedness,
                cycle_detector,
                default_resolver,
            );
            if let VertexValue::Struct(st) = &state.arena.vertex(struct_vertex).value
                && let Some(df) = st.dynamic_fields.get(dyn_idx)
            {
                if is_label {
                    if let Some(k) = &df.resolved_key {
                        return state
                            .arena
                            .alloc_val(VertexValue::string(k.clone()), df.span);
                    }
                } else if let Some(vid) = df.resolved_vertex {
                    eval_vertex_with_policies(
                        vid,
                        state,
                        unifier,
                        bound_checker,
                        closedness,
                        cycle_detector,
                        default_resolver,
                    );
                    return vid;
                }
            }
            state.arena.alloc_val(
                VertexValue::bottom(BottomKind::Incomplete, "unresolved dynamic alias", span),
                span,
            )
        }
        _ => state.arena.alloc_val(
            VertexValue::bottom(BottomKind::Incomplete, "unbound alias slot", span),
            span,
        ),
    }
}

pub(crate) fn eval_universe(sym: UniverseSymbol) -> VertexValue {
    let span = Span::dummy();
    match sym {
        UniverseSymbol::SelfValue => VertexValue::bottom(
            BottomKind::Incomplete,
            "self requires an enclosing value",
            span,
        ),
        UniverseSymbol::Top => VertexValue::Top,
        UniverseSymbol::Null => VertexValue::Null,
        UniverseSymbol::True => VertexValue::Bool(Some(true)),
        UniverseSymbol::False => VertexValue::Bool(Some(false)),
        UniverseSymbol::Bool => VertexValue::Bool(None),
        UniverseSymbol::Int => VertexValue::int_type(),
        UniverseSymbol::Float => VertexValue::float_type(),
        UniverseSymbol::Number => VertexValue::number_type(),
        UniverseSymbol::String => VertexValue::string_type(),
        UniverseSymbol::Bytes => VertexValue::bytes_type(),
        UniverseSymbol::Rune => int_range_type("0", "1114111", span),
        UniverseSymbol::Uint => int_lower_type("0", span),
        UniverseSymbol::Uint8 => int_range_type("0", "255", span),
        UniverseSymbol::Uint16 => int_range_type("0", "65535", span),
        UniverseSymbol::Uint32 => int_range_type("0", "4294967295", span),
        UniverseSymbol::Uint64 => int_range_type("0", "18446744073709551615", span),
        UniverseSymbol::Uint128 => {
            int_range_type("0", "340282366920938463463374607431768211455", span)
        }
        UniverseSymbol::Int8 => int_range_type("-128", "127", span),
        UniverseSymbol::Int16 => int_range_type("-32768", "32767", span),
        UniverseSymbol::Int32 => int_range_type("-2147483648", "2147483647", span),
        UniverseSymbol::Int64 => {
            int_range_type("-9223372036854775808", "9223372036854775807", span)
        }
        UniverseSymbol::Int128 => int_range_type(
            "-170141183460469231731687303715884105728",
            "170141183460469231731687303715884105727",
            span,
        ),
        UniverseSymbol::Float32 => float_range_type(
            "-3.40282346638528859811704183484516925440e+38",
            "3.40282346638528859811704183484516925440e+38",
            span,
        ),
        UniverseSymbol::Float64 => float_range_type(
            "-1.797693134862315708145274237317043567981e+308",
            "1.797693134862315708145274237317043567981e+308",
            span,
        ),
        UniverseSymbol::Len
        | UniverseSymbol::MatchN
        | UniverseSymbol::MatchIf
        | UniverseSymbol::Close
        | UniverseSymbol::CloseAll
        | UniverseSymbol::Reclose
        | UniverseSymbol::And
        | UniverseSymbol::Or
        | UniverseSymbol::Div
        | UniverseSymbol::Mod
        | UniverseSymbol::Quo
        | UniverseSymbol::Rem
        | UniverseSymbol::Error => VertexValue::Builtin(BuiltinTarget::UniverseFn(sym)),
    }
}

fn eval_import<R: StdlibRegistry>(
    import_id: u32,
    env: EnvId,
    span: Span,
    state: &EngineState<'_, R>,
) -> VertexValue {
    let imp = *state.hir.import_by_raw(import_id);
    let base_path = state.hir.str(imp.import_path);
    let lookup_key = match imp.pkg_qualifier {
        Some(q) => format!("{base_path}:{}", state.hir.str(q)),
        None => base_path.to_string(),
    };

    let mut cur = env;
    loop {
        let frame = state.arena.env(cur);
        if let Some(pkg_idx) = frame.eval_pkg {
            if let Some(entry) = state.packages[pkg_idx]
                .import_targets
                .get(&lookup_key)
                .or_else(|| state.packages[pkg_idx].import_targets.get(base_path))
            {
                match entry {
                    crate::graph::ResolvedImportEntry::Stdlib(path) => {
                        if !state.stdlib.has_package(path) {
                            return VertexValue::bottom(
                                BottomKind::EvalError,
                                format!("builtin package {path:?} undefined"),
                                imp.span,
                            );
                        }
                        return VertexValue::Builtin(BuiltinTarget::StdlibPkg {
                            import_path: path.clone(),
                        });
                    }
                    crate::graph::ResolvedImportEntry::Package(target_idx) => {
                        let target_root = state.packages[*target_idx].root_vertex;
                        return VertexValue::Builtin(BuiltinTarget::CuePackage {
                            pkg_idx: *target_idx,
                            root_vertex: target_root,
                        });
                    }
                }
            }
            break;
        }
        let Some(p) = frame.parent else { break };
        cur = p;
    }

    if state.stdlib.has_package(base_path) {
        return VertexValue::Builtin(BuiltinTarget::StdlibPkg {
            import_path: base_path.to_string(),
        });
    }

    VertexValue::bottom(
        BottomKind::EvalError,
        format!("imported package '{lookup_key}' not found"),
        span,
    )
}

fn int_lower_type(lo: &str, span: Span) -> VertexValue {
    let lo_i = parse_cue_int(lo).unwrap_or_else(|_| CueInt::zero());
    VertexValue::Int {
        concrete: None,
        bounds: vec![BoundConstraint {
            op: BoundOp::Ge,
            rhs: BoundRhs::Int(lo_i),
            span,
        }],
        validators: Vec::new(),
    }
}

fn int_range_type(lo: &str, hi: &str, span: Span) -> VertexValue {
    let lo_i = parse_cue_int(lo).unwrap_or_else(|_| CueInt::zero());
    let hi_i = parse_cue_int(hi).unwrap_or_else(|_| CueInt::zero());
    VertexValue::Int {
        concrete: None,
        bounds: vec![
            BoundConstraint {
                op: BoundOp::Ge,
                rhs: BoundRhs::Int(lo_i),
                span,
            },
            BoundConstraint {
                op: BoundOp::Le,
                rhs: BoundRhs::Int(hi_i),
                span,
            },
        ],
        validators: Vec::new(),
    }
}

fn float_range_type(lo: &str, hi: &str, span: Span) -> VertexValue {
    let lo_f = parse_cue_float(lo).unwrap_or_else(|_| CueFloat::from_cue_int(&CueInt::zero()));
    let hi_f = parse_cue_float(hi).unwrap_or_else(|_| CueFloat::from_cue_int(&CueInt::zero()));
    // Predeclared float32 and float64 are bounded numbers: both
    // integral and floating-point values within the range are valid.
    VertexValue::Number {
        bounds: vec![
            BoundConstraint {
                op: BoundOp::Ge,
                rhs: BoundRhs::Float(lo_f),
                span,
            },
            BoundConstraint {
                op: BoundOp::Le,
                rhs: BoundRhs::Float(hi_f),
                span,
            },
        ],
        validators: Vec::new(),
    }
}

pub(crate) fn comprehension_tests_bottom(comp_id: HirComprehensionId, hir: &HirArena) -> bool {
    let comp = hir.comprehension(comp_id);
    for &cid in hir.clause_list(comp.clauses) {
        if let HirClause::If { cond, .. } = hir.clause(cid)
            && expr_has_bottom_test(*cond, hir)
        {
            return true;
        }
    }
    false
}

fn expr_has_bottom_test(expr_id: HirExprId, hir: &HirArena) -> bool {
    match hir.expr(expr_id) {
        HirExpr::Bottom(_) => true,
        HirExpr::Binary { lhs, rhs, .. } => {
            expr_has_bottom_test(*lhs, hir) || expr_has_bottom_test(*rhs, hir)
        }
        HirExpr::Unary { expr, .. } => expr_has_bottom_test(*expr, hir),
        _ => false,
    }
}

pub(crate) fn apply_inherited_closed_to_value(
    val: &mut VertexValue,
    env: EnvId,
    span: Span,
    arena: &mut EvalArena,
) {
    match val {
        VertexValue::Struct(st_arc) => {
            if !st_arc.has_ellipsis
                && !st_arc
                    .closed_sets
                    .iter()
                    .any(|cs| cs.from_enclosing_def && cs.def_env == Some(env))
            {
                let st = Arc::make_mut(st_arc);
                let allowed_fields: SmallVec<[LabelId; 8]> = st
                    .fields
                    .iter()
                    .filter(|f| f.label.is_regular())
                    .map(|f| f.label)
                    .collect();
                let patterns: SmallVec<[VertexId; 2]> =
                    st.patterns.iter().map(|p| p.pattern).collect();
                st.is_closed = true;
                st.closed_sets.push(crate::graph::ClosedSet {
                    allowed_fields,
                    patterns,
                    is_open: false,
                    definition: None,
                    close_call: None,
                    from_enclosing_def: true,
                    def_env: Some(env),
                    conjunct_env: Some(env),
                    closed_group: arena.env(env).closed_group,
                    parent_groups: SmallVec::new(),
                    span,
                });
            }
        }
        VertexValue::Disjunction(disj) => {
            let variants = disj.variants.clone();
            for b in &variants {
                let mut bv = arena.vertex(b.vertex).value.clone();
                apply_inherited_closed_to_value(&mut bv, env, span, arena);
                let vm = arena.vertex_mut(b.vertex);
                vm.value = bv;
                vm.mat_flags = 0;
            }
        }
        _ => {}
    }
}
