//! Run sibling comprehensions that provide a condition or iteration source
//! before the ones reading it. A speculative read can otherwise cache a
//! default, a missing optional field, or even an empty list in a helper field.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rscue_core::{LabelId, Span};
use rscue_hir::{
    self as hir, HirArena, HirClause, HirComprehensionId, HirExpr, HirExprId, HirStructId,
    HirVisitor, ResolvedRef,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::{
    ConjunctSource, EnvId, EvalArena, PendingComp, SlotSource, VertexId, VertexValue,
    walk_env_depth,
};

type Order = SmallVec<[usize; 4]>;
type Path = SmallVec<[LabelId; 4]>;

pub(super) fn order(
    pending: &[PendingComp],
    done: &[bool],
    target: VertexId,
    arena: &EvalArena,
    hir: &HirArena,
) -> Order {
    let active: Order = (0..pending.len())
        .filter(|&i| !done[i] && !pending[i].has_bottom_test)
        .collect();
    if active.len() < 2 {
        return active;
    }
    let mut writers: FxHashMap<LabelId, SmallVec<[usize; 1]>> = FxHashMap::default();
    for &i in &active {
        let comp = hir.comprehension(pending[i].comp_id);
        if let HirExpr::Struct { struct_id, .. } = hir.expr(comp.body) {
            for &id in hir.field_list(hir.hir_struct(*struct_id).fields) {
                writers.entry(hir.field(id).label).or_default().push(i);
            }
        }
    }
    if writers.is_empty() {
        return active;
    }

    let mut readers: FxHashMap<usize, Order> = FxHashMap::default();
    let mut incoming = vec![0; pending.len()];
    let mut reads = Reads {
        target,
        arena,
        env: pending[active[0]].env,
        depth: 0,
        fields: FxHashSet::default(),
        seen: FxHashSet::default(),
        work: Vec::new(),
    };
    for &i in &active {
        reads.collect(&pending[i], hir);
        for path in &reads.fields {
            let label = path.last().unwrap();
            if let Some(writing) = writers.get(label) {
                for &writer in writing {
                    if writer != i
                        && writes_path(hir.comprehension(pending[writer].comp_id).body, path, hir)
                    {
                        readers.entry(writer).or_default().push(i);
                        incoming[i] += 1;
                    }
                }
            }
        }
    }
    if readers.is_empty() {
        return active;
    }
    // Keep independent declarations in source order. Leave genuine cycles
    // to normal evaluation, which can still resolve them using fixed values.
    let mut ready: BinaryHeap<_> = active
        .iter()
        .filter(|&&i| incoming[i] == 0)
        .map(|&i| Reverse(i))
        .collect();
    let mut ordered = Order::new();
    while let Some(Reverse(i)) = ready.pop() {
        ordered.push(i);
        if let Some(uses) = readers.get(&i) {
            for &reader in uses {
                incoming[reader] -= 1;
                if incoming[reader] == 0 {
                    ready.push(Reverse(reader));
                }
            }
        }
    }
    ordered.extend(active.into_iter().filter(|&i| incoming[i] > 0));
    ordered
}

// Treat "a.items" and "a.ready" independently. A loop reading one
// and writing the other would otherwise create an artificial cycle.
fn writes_path(value: HirExprId, reversed: &[LabelId], hir: &HirArena) -> bool {
    let Some((&label, rest)) = reversed.split_last() else {
        return true;
    };
    let HirExpr::Struct { struct_id, .. } = hir.expr(value) else {
        return false;
    };
    hir.field_list(hir.hir_struct(*struct_id).fields)
        .iter()
        .any(|&id| {
            let field = hir.field(id);
            field.label == label
                && hir
                    .field_conjuncts(field.conjuncts)
                    .iter()
                    .any(|c| writes_path(c.value, rest, hir))
        })
}

/// Follow local field and let references without evaluating them. Track
/// lexical depth so a shadowed name in a nested struct cannot add an edge.
struct Reads<'a> {
    target: VertexId,
    arena: &'a EvalArena,
    env: EnvId,
    depth: u16,
    fields: FxHashSet<Path>,
    seen: FxHashSet<(EnvId, HirExprId)>,
    work: Vec<(EnvId, HirExprId)>,
}

impl Reads<'_> {
    fn collect(&mut self, comp: &PendingComp, hir: &HirArena) {
        self.fields.clear();
        self.seen.clear();
        self.env = comp.env;
        self.clauses(hir, comp.comp_id);
        self.depth = 0;
        while let Some((env, expr)) = self.work.pop() {
            if self.seen.insert((env, expr)) {
                self.env = env;
                self.visit_expr(hir, expr);
            }
        }
    }

    fn clauses(&mut self, hir: &HirArena, id: HirComprehensionId) {
        for &clause in hir.clause_list(hir.comprehension(id).clauses) {
            self.visit_clause(hir, clause);
            if matches!(
                hir.clause(clause),
                HirClause::For { .. }
                    | HirClause::Let { .. }
                    | HirClause::Try {
                        binding: Some(_),
                        ..
                    }
            ) {
                self.depth += 1;
            }
        }
    }

    fn record(&mut self, reference: ResolvedRef, mut path: Path) {
        let (ResolvedRef::Field { depth, .. } | ResolvedRef::Let { depth, .. }) = reference else {
            return;
        };
        let Some(env) = depth
            .checked_sub(self.depth)
            .and_then(|d| walk_env_depth(self.env, d, self.arena))
        else {
            return;
        };
        let frame = self.arena.env(env);
        if frame.vertex != Some(self.target) {
            return;
        }
        if let ResolvedRef::Field { label, .. } = reference {
            path.push(label);
            if self.fields.insert(path)
                && let VertexValue::Struct(st) = &self.arena.vertex(self.target).value
                && let Some(field) = st.get_field(label)
            {
                for c in &self.arena.vertex(field.value).conjuncts {
                    if let ConjunctSource::Expr(expr) = c.source {
                        self.work.push((c.env, expr));
                    }
                }
            }
        } else if let ResolvedRef::Let { slot, .. } = reference
            && let Some((_, SlotSource::LetExpr { expr, .. })) =
                frame.lets.iter().find(|(s, _)| *s == slot)
        {
            self.work.push((env, *expr));
        }
    }
}

impl HirVisitor for Reads<'_> {
    fn visit_ref(&mut self, _: &HirArena, reference: ResolvedRef, _: Span) {
        self.record(reference, Path::new());
    }

    fn visit_struct(&mut self, hir: &HirArena, id: HirStructId) {
        self.depth += 1;
        hir::walk_struct(self, hir, id);
        self.depth -= 1;
    }

    fn visit_expr(&mut self, hir: &HirArena, id: HirExprId) {
        if let HirExpr::Selector { .. } = hir.expr(id) {
            let mut base = id;
            let mut path = Path::new();
            while let HirExpr::Selector {
                base: next, label, ..
            } = *hir.expr(base)
            {
                path.push(label);
                base = next;
            }
            if let HirExpr::Ref { reference, .. } = *hir.expr(base) {
                self.record(reference, path);
            } else {
                self.visit_expr(hir, base);
            }
            return;
        }
        let alias = matches!(hir.expr(id), HirExpr::ValueAlias { .. });
        self.depth += u16::from(alias);
        hir::walk_expr(self, hir, id);
        self.depth -= u16::from(alias);
    }

    fn visit_comprehension(&mut self, hir: &HirArena, id: HirComprehensionId) {
        let depth = self.depth;
        self.clauses(hir, id);
        let comp = hir.comprehension(id);
        self.visit_expr(hir, comp.body);
        self.depth = depth;
        if let Some(fb) = &comp.fallback {
            self.visit_expr(hir, fb.body);
        }
    }
}
