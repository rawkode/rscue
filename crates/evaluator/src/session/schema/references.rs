//! Source information which cannot be recovered from a normalized number.
//! Inspecting a schema may require the names of the *referenced* constants
//! in a choice, even when unification simplified it to a single integer.
use super::*;
use crate::eval_ops::walk_env_depth;
use crate::graph::{EnvId, EvalArena};
use rscue_core::{CueInt, ValueView};
use rscue_hir::HirBinaryOp;

/// A frozen, independent view of a schema specialized to an input shape.
#[derive(Debug)]
pub struct SchemaInspection {
    pub(super) value: EvaluatedValue,
    pub(super) references: FxHashMap<usize, References>,
}

/// Index only nodes with meaningful source information. Keys are stable
/// identities in the frozen DAG owned by this inspection, never dereferenced.
fn key(node: &dyn ValueView) -> usize {
    std::ptr::from_ref(node).cast::<()>() as usize
}

impl SchemaInspection {
    /// Root value. Pass this or a descendant to the source queries below.
    pub fn root(&self) -> &EvalNode {
        self.value.root_node()
    }

    /// Whether the constraint is written as a disjunction, as opposed to
    /// a reference to a named set of alternatives or a conjunction.
    pub fn is_direct_disjunction(&self, node: &dyn ValueView) -> bool {
        self.references
            .get(&key(node))
            .is_some_and(|r| r.disjunction)
    }

    /// Lookup a named integer alternative (without its leading '#').
    /// Only references within this choice are candidates. A sibling
    /// definition with the right name and value is not an alternative.
    pub fn integer_symbol(&self, node: &dyn ValueView, name: &str) -> Option<&CueInt> {
        self.references
            .get(&key(node))?
            .symbols
            .iter()
            .find_map(|(symbol, n)| (symbol == name).then_some(n))
    }
}

#[derive(Debug, Default)]
pub(super) struct References {
    disjunction: bool,
    symbols: Vec<(String, CueInt)>,
}

pub(super) fn collect(
    arena: &EvalArena,
    hir: &HirArena,
    nodes: &FxHashMap<VertexId, Arc<EvalNode>>,
) -> FxHashMap<usize, References> {
    let mut result = FxHashMap::default();
    for (&id, node) in nodes {
        if !matches!(
            arena.vertex(id).value,
            VertexValue::Disjunction(_) | VertexValue::Int { .. }
        ) {
            continue;
        }
        let mut refs = References::default();
        let mut seen = FxHashSet::default();
        let mut pending = vec![(id, false, true)];
        while let Some((vertex, in_choice, direct)) = pending.pop() {
            if !seen.insert((vertex, in_choice)) {
                continue;
            }
            for conjunct in &arena.vertex(vertex).conjuncts {
                match conjunct.source {
                    ConjunctSource::Expr(expr) => {
                        refs.expression(
                            hir,
                            arena,
                            conjunct.env,
                            expr,
                            in_choice,
                            direct,
                            &mut pending,
                        );
                    }
                    ConjunctSource::Vertex(child) => pending.push((child, in_choice, direct)),
                    _ => {}
                }
            }
        }
        if refs.disjunction || !refs.symbols.is_empty() {
            result.insert(key(node.as_ref()), refs);
        }
    }
    result
}

impl References {
    #[allow(clippy::too_many_arguments)]
    fn expression(
        &mut self,
        hir: &HirArena,
        arena: &EvalArena,
        env: EnvId,
        root: HirExprId,
        choice: bool,
        direct: bool,
        pending: &mut Vec<(VertexId, bool, bool)>,
    ) {
        let mut work = vec![(root, choice)];
        while let Some((expr, in_choice)) = work.pop() {
            match *hir.expr(expr) {
                HirExpr::Disjunction { arms, .. } => {
                    self.disjunction |= direct && expr == root;
                    work.extend(
                        hir.disjunction_arms(arms)
                            .iter()
                            .rev()
                            .map(|a| (a.expr, true)),
                    );
                }
                HirExpr::Binary {
                    op: HirBinaryOp::And,
                    lhs,
                    rhs,
                    ..
                } => {
                    work.extend([(rhs, true), (lhs, true)]);
                }
                HirExpr::Ref {
                    reference: ResolvedRef::Field { depth, label },
                    ..
                } => {
                    let Some(parent) =
                        walk_env_depth(env, depth, arena).and_then(|f| arena.env(f).vertex)
                    else {
                        continue;
                    };
                    let VertexValue::Struct(st) = &arena.vertex(parent).value else {
                        continue;
                    };
                    let Some(field) = st.get_field(label) else {
                        continue;
                    };
                    if in_choice
                        && label.is_definition()
                        && let Some(symbol) = hir.label(label).strip_prefix('#')
                        && let VertexValue::Int {
                            concrete: Some(n), ..
                        } = &arena.vertex(field.value).value
                    {
                        self.symbols.push((symbol.to_owned(), n.clone()));
                    } else {
                        pending.push((field.value, in_choice, false));
                    }
                }
                _ => {}
            }
        }
    }
}
