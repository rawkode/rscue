//! Run sibling comprehensions that provide a condition or iteration source
//! before the ones reading it. A speculative read can otherwise cache a
//! default, a missing optional field, or even an empty list in a helper field.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rscue_core::{Interner, LabelId, Span};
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
enum Priority {
    #[default]
    Producer,
    Reader,
    Absence,
}

#[derive(Clone, Copy, Default)]
struct Input {
    reads_field: bool,
    priority: Priority,
}

pub(super) fn order(
    pending: &[PendingComp],
    target: VertexId,
    arena: &EvalArena,
    hir: &HirArena,
) -> SmallVec<[(usize, bool); 4]> {
    let active: Order = (0..pending.len()).filter(|&i| !pending[i].done).collect();
    if active.len() < 2 {
        return active.into_iter().map(|i| (i, false)).collect();
    }
    let mut inputs: SmallVec<[Input; 4]> = smallvec::smallvec![Input::default(); pending.len()];
    let mut writers: FxHashMap<LabelId, SmallVec<[usize; 1]>> = FxHashMap::default();
    let mut readers: FxHashMap<Path, Order> = FxHashMap::default();
    let mut reads = Reads::new(target, arena, pending[active[0]].env);
    for &i in &active {
        let pc = &pending[i];
        let comp = hir.comprehension(pc.comp_id);
        let mut expands = false;
        for body in [Some(comp.body), comp.fallback.map(|fb| fb.body)]
            .into_iter()
            .flatten()
        {
            if let HirExpr::Struct { struct_id, .. } = hir.expr(body) {
                let st = hir.hir_struct(*struct_id);
                expands |= !st.dynamic_fields.is_empty()
                    || !st.comprehensions.is_empty()
                    || !st.embeddings.is_empty();
                for &id in hir.field_list(st.fields) {
                    let entries = writers.entry(hir.field(id).label).or_default();
                    if entries.last() != Some(&i) {
                        entries.push(i);
                    }
                }
            }
        }
        reads.collect(pc, hir);
        let reads_field = !reads.fields.is_empty();
        // A nested guard or computed label can supply a field even when
        // the outer literal has no statically visible matching declaration.
        let priority = if pc.has_bottom_test {
            Priority::Absence
        } else if reads_field && !expands {
            Priority::Reader
        } else {
            Priority::Producer
        };
        inputs[i] = Input {
            reads_field,
            priority,
        };
        for path in reads.fields.drain() {
            readers.entry(path).or_default().push(i);
        }
    }
    let mut dependencies = Dependencies::new(pending.len());
    for (path, uses) in readers {
        let Some(label) = path.last() else {
            // Bare self observes the complete field set. A single shared
            // dependency covers all readers, even on a wide comprehension.
            dependencies.add(active.iter().copied(), uses);
            continue;
        };
        let Some(candidates) = writers.get(label) else {
            continue;
        };
        let matching = candidates.iter().copied().filter(|&writer| {
            let comp = hir.comprehension(pending[writer].comp_id);
            path.len() == 1
                || writes_path(comp.body, &path, hir)
                || comp
                    .fallback
                    .is_some_and(|fb| writes_path(fb.body, &path, hir))
        });
        dependencies.add(matching, uses);
    }
    dependencies
        .order(active, |i| inputs[i].priority)
        .into_iter()
        .map(|i| (i, inputs[i].reads_field))
        .collect()
}

// Resolving a key selects defaults, and that choice cannot be undone by
// a later unification. Let any siblings writing the input run first. Only
// inspect keys that are new or still unresolved in this expansion pass.
pub(super) fn blocked_keys(
    pending: &[PendingComp],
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
    for comp in pending {
        if !comp.done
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
            let Some(&label) = path.last() else {
                return !writers.is_empty();
            };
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

    fn order(mut self, active: Order, priority: impl Fn(usize) -> Priority) -> Order {
        if self.paths.is_empty() && active.iter().map(|&i| priority(i)).is_sorted() {
            return active;
        }
        let incoming = &mut self.incoming;
        // Keep independent declarations in source order. Leave genuine cycles
        // to normal evaluation, which can still resolve them using fixed values.
        let mut ready: BinaryHeap<_> = active
            .iter()
            .filter(|&&i| incoming[i] == 0)
            .map(|&i| Reverse((priority(i), i)))
            .collect();
        let mut ordered = Order::new();
        while let Some(Reverse((_, i))) = ready.pop() {
            ordered.push(i);
            if let Some(paths) = self.by_writer.get(&i) {
                for &id in paths {
                    for &reader in self.paths[id].writer_finished() {
                        incoming[reader] -= 1;
                        if incoming[reader] == 0 {
                            ready.push(Reverse((priority(reader), reader)));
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
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Expr(HirExprId),
    Struct(HirStructId),
}

struct Reads<'a> {
    target: VertexId,
    arena: &'a EvalArena,
    env: EnvId,
    depth: u16,
    fields: FxHashSet<Path>,
    seen: FxHashSet<(EnvId, Source)>,
    work: Vec<(EnvId, Source)>,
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
                match expr {
                    Source::Expr(expr) => self.visit_expr(hir, expr),
                    Source::Struct(id) => self.visit_struct(hir, id),
                }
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

    fn record(&mut self, hir: &HirArena, reference: ResolvedRef, mut path: Path) {
        let depth = match reference {
            ResolvedRef::SelfValue { depth }
            | ResolvedRef::Field { depth, .. }
            | ResolvedRef::Let { depth, .. }
            | ResolvedRef::Alias { depth, .. } => depth,
            _ => return,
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
        let reference = if let ResolvedRef::Let { slot, .. } = reference {
            let Some((_, SlotSource::LetExpr { expr, .. })) =
                frame.lets.iter().find(|(s, _)| *s == slot)
            else {
                return;
            };
            // Keep the selector on a lexical alias, as in let R = self
            // followed by R.enabled. Otherwise every sibling looks relevant.
            if matches!(
                hir.expr(*expr),
                HirExpr::Ref {
                    reference: ResolvedRef::SelfValue { depth: 0 },
                    ..
                }
            ) {
                ResolvedRef::SelfValue { depth }
            } else {
                self.work.push((env, Source::Expr(*expr)));
                return;
            }
        } else {
            reference
        };
        let reference = if let ResolvedRef::SelfValue { .. } = reference {
            let Some(label) = path.pop() else {
                self.fields.insert(path);
                return;
            };
            ResolvedRef::Field { depth, label }
        } else if let ResolvedRef::Alias { slot, .. } = reference {
            let Some((
                _,
                SlotSource::FieldValue {
                    struct_vertex,
                    label,
                },
            )) = frame.aliases.iter().find(|(id, _)| *id == slot)
            else {
                return;
            };
            if *struct_vertex != self.target {
                return;
            }
            ResolvedRef::Field {
                depth,
                label: *label,
            }
        } else {
            reference
        };
        if let ResolvedRef::Field { label, .. } = reference {
            path.push(label);
            if self.fields.insert(path)
                && let VertexValue::Struct(st) = &self.arena.vertex(self.target).value
                && let Some(field) = st.get_field(label)
            {
                for c in &self.arena.vertex(field.value).conjuncts {
                    let source = match c.source {
                        ConjunctSource::Expr(expr) => Source::Expr(expr),
                        ConjunctSource::Struct(id) => Source::Struct(id),
                        _ => continue,
                    };
                    self.work.push((c.env, source));
                }
            }
        }
    }
}

impl HirVisitor for Reads<'_> {
    fn visit_ref(&mut self, hir: &HirArena, reference: ResolvedRef, _: Span) {
        self.record(hir, reference, Path::new());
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
                self.record(hir, reference, path);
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

#[cfg(test)]
mod tests {
    use super::{Dependencies, Order, Priority};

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
            assert_eq!(
                dependencies.order(active, |_| Priority::Producer),
                expected,
                "masks {masks:x}"
            );
        }
    }
}
