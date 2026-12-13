//! Run sibling comprehensions that provide a condition or iteration source
//! before the ones reading it. A speculative read can otherwise cache a
//! default, a missing optional field, or even an empty list in a helper field.
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use rscue_core::{BottomKind, Interner, LabelId, Span};
use rscue_hir::{
    self as hir, HirArena, HirClause, HirComprehensionId, HirExpr, HirExprId, HirStructId,
    HirVisitor, ResolvedRef,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::{
    BottomPayload, ConjunctSource, EngineState, EnvId, EvalArena, EvalState, FieldConstraint,
    PendingComp, SlotSource, StructData, VertexId, VertexValue, walk_env_depth,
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

    let mut readers: FxHashMap<Path, Order> = FxHashMap::default();
    let mut reads = Reads::new(target, arena, pending[active[0]].env);
    for &i in &active {
        reads.collect(&pending[i], hir);
        for path in reads.fields.drain() {
            if writers.contains_key(path.last().unwrap()) {
                readers.entry(path).or_default().push(i);
            }
        }
    }
    if readers.is_empty() {
        return active;
    }

    let mut dependencies = Dependencies::new(pending.len());
    for (path, uses) in readers {
        let candidates = &writers[path.last().unwrap()];
        let matching = candidates.iter().copied().filter(|&writer| {
            path.len() == 1
                || writes_path(hir.comprehension(pending[writer].comp_id).body, &path, hir)
        });
        dependencies.add(matching, uses);
    }
    dependencies.order(active)
}

// Resolving a key selects defaults, and that choice cannot be undone by
// a later unification. Let any siblings writing the input run first. Only
// inspect keys that are new or still unresolved in this expansion pass.
pub(super) fn blocked_keys(
    pending: &[PendingComp],
    done: &[bool],
    target: VertexId,
    arena: &EvalArena,
    hir: &HirArena,
    indices: impl Iterator<Item = usize> + Clone,
) -> FxHashSet<usize> {
    let mut blocked = FxHashSet::default();
    let Some(first) = indices.clone().next() else {
        return blocked;
    };
    let VertexValue::Struct(st) = &arena.vertex(target).value else {
        return blocked;
    };
    let mut writers = FxHashSet::default();
    for (comp, &finished) in pending.iter().zip(done) {
        if !finished
            && let HirExpr::Struct { struct_id, .. } =
                hir.expr(hir.comprehension(comp.comp_id).body)
        {
            for &id in hir.field_list(hir.hir_struct(*struct_id).fields) {
                writers.insert(hir.field(id).label);
            }
        }
    }
    let literals: FxHashSet<_> = indices
        .clone()
        .filter_map(|i| match *hir.expr(st.dynamic_fields[i].key_expr) {
            HirExpr::String { value, .. } => Some(value),
            _ => None,
        })
        .collect();
    if writers.is_empty() && literals.is_empty() {
        return blocked;
    }
    let mut reads = Reads::new(target, arena, st.dynamic_fields[first].env);
    for i in indices {
        let field = &st.dynamic_fields[i];
        reads.fields.clear();
        reads.seen.clear();
        reads.env = field.env;
        reads.visit_expr(hir, field.key_expr);
        reads.follow(hir);
        if reads.fields.iter().any(|path| {
            let label = *path.last().unwrap();
            writers.contains(&label)
                || label.is_regular() && literals.contains(&hir.interner().label_str_id(label))
        }) {
            blocked.insert(i);
        }
    }
    blocked
}

// One counter per field path avoids an edge for every pair of readers
// and writers. A reader that also writes waits only for the other writers.
struct Dependency {
    remaining: usize,
    self_reader: Option<usize>,
    readers: Order,
}

impl Dependency {
    fn writer_finished(&mut self) -> &[usize] {
        self.remaining -= 1;
        match self.remaining {
            0 => &self.readers,
            1 => self.self_reader.as_slice(),
            _ => &[],
        }
    }
}

struct Dependencies {
    paths: Vec<Dependency>,
    by_writer: FxHashMap<usize, SmallVec<[usize; 1]>>,
    incoming: Vec<usize>,
}

impl Dependencies {
    fn new(count: usize) -> Self {
        Self {
            paths: Vec::new(),
            by_writer: FxHashMap::default(),
            incoming: vec![0; count],
        }
    }

    fn add(&mut self, writers: impl Iterator<Item = usize>, mut readers: Order) {
        let mut remaining = 0;
        let mut overlap = None;
        for writer in writers {
            self.by_writer
                .entry(writer)
                .or_default()
                .push(self.paths.len());
            remaining += 1;
            // Readers arrive in source order. If two of them both write,
            // they wait for one another and remaining can never reach one.
            if let Ok(position) = readers.binary_search(&writer) {
                overlap = Some(position);
            }
        }
        if remaining == 0 {
            return;
        }
        let self_reader = overlap.map(|position| readers.swap_remove(position));
        if remaining > 1
            && let Some(reader) = self_reader
        {
            self.incoming[reader] += 1;
        }
        for &reader in &readers {
            self.incoming[reader] += 1;
        }
        self.paths.push(Dependency {
            remaining,
            self_reader,
            readers,
        });
    }

    fn order(mut self, active: Order) -> Order {
        if self.paths.is_empty() {
            return active;
        }
        let incoming = &mut self.incoming;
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
            if let Some(paths) = self.by_writer.get(&i) {
                for &id in paths {
                    for &reader in self.paths[id].writer_finished() {
                        incoming[reader] -= 1;
                        if incoming[reader] == 0 {
                            ready.push(Reverse(reader));
                        }
                    }
                }
            }
        }
        ordered.extend(active.into_iter().filter(|&i| incoming[i] > 0));
        ordered
    }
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

impl<'a> Reads<'a> {
    fn new(target: VertexId, arena: &'a EvalArena, env: EnvId) -> Self {
        Self {
            target,
            arena,
            env,
            depth: 0,
            fields: FxHashSet::default(),
            seen: FxHashSet::default(),
            work: Vec::new(),
        }
    }

    fn collect(&mut self, comp: &PendingComp, hir: &HirArena) {
        self.fields.clear();
        self.seen.clear();
        self.env = comp.env;
        self.clauses(hir, comp.comp_id);
        self.depth = 0;
        self.follow(hir);
    }

    fn follow(&mut self, hir: &HirArena) {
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

#[cfg(test)]
mod tests {
    use super::{Dependencies, Order};

    #[test]
    fn shared_paths_preserve_pairwise_dependencies_and_source_order() {
        // Every combination of readers and writers on two fields, including
        // self-reads, cycles and declarations that depend on both fields.
        for masks in 0_usize..4096 {
            let mut dependencies = Dependencies::new(3);
            let mut waiting = [0; 3];
            let active: Order = (0..3).collect();
            for shift in [0, 6] {
                let writers = (masks >> shift) & 7;
                let readers = (masks >> (shift + 3)) & 7;
                let using = |bits: usize| (0..3).filter(move |i| bits & (1 << i) != 0);
                for i in using(readers) {
                    waiting[i] |= writers & !(1 << i);
                }
                dependencies.add(using(writers), using(readers).collect());
            }
            let mut expected = Order::new();
            let mut unfinished = active.clone();
            while let Some(index) = unfinished.iter().position(|&i| waiting[i] == 0) {
                let writer = unfinished.remove(index);
                expected.push(writer);
                for inputs in &mut waiting {
                    *inputs &= !(1 << writer);
                }
            }
            expected.extend(unfinished);
            assert_eq!(dependencies.order(active), expected, "masks {masks:x}");
        }
    }
}
