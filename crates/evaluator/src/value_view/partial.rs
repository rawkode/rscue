//! Source expressions for partial CUE output. The span of the first
//! incomplete operand can miss operators and other declarations on a field.
//! Read the original conjuncts without forcing any additional evaluation.

use std::fmt::Write;
use std::sync::Arc;

use rscue_core::{BottomKind, DynSourceMap, Span, Spanned};
use rscue_hir::{
    HirArena, HirClause, HirComprehensionId, HirExpr, HirExprId, HirStructId, HirVisitor,
    ResolvedRef, walk_struct,
};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{EvalNode, Origin};
use crate::engine::EngineState;
use crate::eval_ops::walk_env_depth;
use crate::graph::{Conjunct, ConjunctSource, EnvId, EvalArena, SlotSource, VertexId, VertexValue};

impl Origin<'_> {
    pub(super) fn partial_expression(
        self,
        arena: &EvalArena,
        conjuncts: &[Conjunct],
    ) -> Option<Box<str>> {
        let mut renderer = Renderer {
            hir: self.hir,
            sources: self.sources?,
            arena,
            selection: None,
        };
        renderer.conjunction(conjuncts).map(String::into_boxed_str)
    }
}

/// Standalone selections need bindings for the fields that would normally
/// surround them. Keep the original bottom for validation and data export.
pub(crate) fn freeze_selection<R>(
    selector: VertexId,
    target: VertexId,
    state: &EngineState<'_, R>,
) -> Option<Arc<EvalNode>> {
    let VertexValue::Bottom(b) = &state.arena.vertex(selector).value else {
        return None;
    };
    if b.kind != BottomKind::Incomplete || b.optional_miss {
        return None;
    }
    let mut renderer = Renderer {
        hir: state.hir,
        sources: state.sources?,
        arena: &state.arena,
        selection: Some(Bindings::default()),
    };
    let mut expression = renderer.conjunction(&state.arena.vertex(target).conjuncts)?;
    // Process each reference once, including references from other bindings.
    // No recursive descent through a potentially cyclic value graph.
    let mut i = 0;
    while let Some(&id) = renderer.selection.as_ref()?.order.get(i) {
        let value = match id {
            Dependency::Field(vertex) => {
                renderer.conjunction(&state.arena.vertex(vertex).conjuncts)?
            }
            Dependency::Let(env, expr) => renderer.expressions(&[(env, expr)])?,
        };
        let binding = &renderer.selection.as_ref()?.fields[&id];
        write!(
            expression,
            "\n\n//cue:path: {}\nlet {} = ",
            binding.path, binding.name
        )
        .ok()?;
        if binding.definition {
            write!(expression, "{{#x: {value}}}").ok()?;
        } else {
            expression.push_str(&value);
        }
        i += 1;
    }
    Some(Arc::new(EvalNode::Deferred {
        error: Box::new(b.to_bottom_data()),
        expression: expression.into_boxed_str(),
        conjunct: None,
        ellipsis: None,
    }))
}

struct Renderer<'a> {
    hir: &'a HirArena,
    sources: &'a dyn DynSourceMap,
    arena: &'a EvalArena,
    selection: Option<Bindings>,
}

impl Renderer<'_> {
    fn conjunction(&mut self, conjuncts: &[Conjunct]) -> Option<String> {
        let mut exprs = smallvec::SmallVec::<[_; 2]>::new();
        for c in conjuncts {
            // Never silently drop constraints without source.
            let ConjunctSource::Expr(id) = c.source else {
                return None;
            };
            exprs.push((c.env, id));
        }
        self.expressions(&exprs)
    }

    fn expressions(&mut self, exprs: &[(EnvId, HirExprId)]) -> Option<String> {
        let mut text = String::new();
        let fields = exprs.len() > 1
            && exprs
                .iter()
                .all(|&(_, id)| matches!(self.hir.expr(id), HirExpr::Struct { .. }));
        for &(env, id) in exprs {
            let expr = self.hir.expr(id);
            let span = expr.span();
            let src = self.sources.dyn_slice(span)?;
            if src.is_empty() {
                return None;
            }
            if fields {
                if text.is_empty() {
                    text.push_str("{\n");
                }
            } else if !text.is_empty() {
                text.push_str(" & ");
            }
            let parens = exprs.len() > 1 && matches!(expr, HirExpr::Disjunction { .. });
            let braces = matches!(expr, HirExpr::Struct { .. })
                && !src.starts_with('{')
                && (!fields || src.starts_with('['));
            if parens {
                text.push('(');
            }
            if braces {
                text.push('{');
            }
            let mut refs = References::default();
            refs.visit_expr(self.hir, id);
            // Expand the body of a multi-clause comprehension over separate
            // lines when its clauses are already laid out vertically.
            for (whole, body) in refs.bodies {
                let Some(value) = self.sources.dyn_slice(body) else {
                    continue;
                };
                if value.starts_with('{')
                    && value.ends_with('}')
                    && value.len() > 2
                    && !value.contains('\n')
                    && self
                        .sources
                        .dyn_slice(whole)
                        .is_some_and(|s| s.contains('\n'))
                {
                    for pos in [body.start + 1, body.end - 1] {
                        refs.items
                            .push((Span::new(body.file, pos, pos), Edit::Newline));
                    }
                }
            }
            refs.items
                .sort_unstable_by_key(|(site, _)| (site.start, site.end));
            let mut at = span.start;
            for (site, edit) in refs.items {
                if site.file != span.file || site.start < at || site.end > span.end {
                    continue;
                }
                let replacement = match edit {
                    Edit::Newline => "\n".to_owned(),
                    Edit::Ref(reference) => {
                        let Some(text) = self.replacement(env, reference, site) else {
                            continue;
                        };
                        text
                    }
                };
                text.push_str(&src[(at - span.start) as usize..(site.start - span.start) as usize]);
                text.push_str(&replacement);
                at = site.end;
            }
            text.push_str(&src[(at - span.start) as usize..]);
            if braces {
                text.push('}');
            }
            if parens {
                text.push(')');
            }
            if fields {
                text.push('\n');
            }
        }
        if fields {
            text.push('}');
        }
        (!text.is_empty()).then_some(text)
    }

    fn replacement(&mut self, env: EnvId, reference: ResolvedRef, site: Span) -> Option<String> {
        match reference {
            ResolvedRef::Import { import_id } => {
                // Standard imports are reconstructed using package names.
                let imp = self.hir.import_by_raw(import_id);
                let path = self.hir.str(imp.import_path);
                let name = path.rsplit('/').next()?;
                (!path.contains('.') && self.hir.str(imp.alias_or_pkg_name) != name)
                    .then(|| name.to_owned())
            }
            ResolvedRef::Field { depth, label } => {
                let bindings = self.selection.as_mut()?;
                let frame = walk_env_depth(env, depth, self.arena)?;
                let parent = self.arena.env(frame).vertex?;
                let VertexValue::Struct(st) = &self.arena.vertex(parent).value else {
                    return None;
                };
                let id = st.get_field(label)?.value;
                let name = self.hir.label(label);
                Some(bindings.reference(Dependency::Field(id), name, label.is_definition()))
            }
            ResolvedRef::Let { depth, slot } => {
                let frame = walk_env_depth(env, depth, self.arena)?;
                let (_, source) = self
                    .arena
                    .env(frame)
                    .lets
                    .iter()
                    .find(|(key, _)| *key == slot)?;
                let key = match source {
                    SlotSource::LetExpr { expr, .. } => {
                        let value = self.hir.expr(*expr);
                        if matches!(
                            value,
                            HirExpr::Ref {
                                reference: ResolvedRef::Universe(_),
                                ..
                            } | HirExpr::Int { .. }
                                | HirExpr::Bool { .. }
                                | HirExpr::Float { .. }
                                | HirExpr::String { .. }
                                | HirExpr::Bytes { .. }
                                | HirExpr::Null(_)
                        ) {
                            return Some(self.sources.dyn_slice(value.span())?.to_owned());
                        }
                        Dependency::Let(frame, *expr)
                    }
                    SlotSource::Vertex(id) => Dependency::Field(*id),
                    SlotSource::Int(n) => return Some(n.to_string()),
                    _ => return None,
                };
                let name = self.sources.dyn_slice(site)?;
                Some(self.selection.as_mut()?.reference(key, name, false))
            }
            _ => None,
        }
    }
}

struct Binding {
    path: String,
    name: String,
    definition: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Dependency {
    Field(VertexId),
    Let(EnvId, HirExprId),
}

#[derive(Default)]
struct Bindings {
    order: Vec<Dependency>,
    fields: FxHashMap<Dependency, Binding>,
    names: FxHashSet<String>,
}

impl Bindings {
    fn reference(&mut self, id: Dependency, path: &str, definition: bool) -> String {
        let binding = self.fields.entry(id).or_insert_with(|| {
            self.order.push(id);
            let mut chars = path.trim_start_matches(['_', '#']).chars();
            let first = chars.next().unwrap_or('X');
            let base = format!("{}{}", first.to_uppercase(), chars.as_str());
            let mut name = base.clone();
            let mut i = 1;
            while !self.names.insert(name.clone()) {
                name = format!("{base}_{i}");
                i += 1;
            }
            Binding {
                path: path.to_owned(),
                name,
                definition,
            }
        });
        if binding.definition {
            format!("{}.#x", binding.name)
        } else {
            binding.name.clone()
        }
    }
}

enum Edit {
    Newline,
    Ref(ResolvedRef),
}

/// Ignore fields declared inside the copied expression. References reaching
/// outside it are relative to the original conjunct's evaluation environment.
#[derive(Default)]
struct References {
    depth: u16,
    items: Vec<(Span, Edit)>,
    bodies: Vec<(Span, Span)>,
}

impl HirVisitor for References {
    fn visit_ref(&mut self, _: &HirArena, reference: ResolvedRef, span: Span) {
        let reference = match reference {
            ResolvedRef::Field { depth, label } if depth >= self.depth => ResolvedRef::Field {
                depth: depth - self.depth,
                label,
            },
            ResolvedRef::Let { depth, slot } if depth >= self.depth => ResolvedRef::Let {
                depth: depth - self.depth,
                slot,
            },
            ResolvedRef::Import { .. } => reference,
            _ => return,
        };
        self.items.push((span, Edit::Ref(reference)));
    }

    fn visit_struct(&mut self, hir: &HirArena, id: HirStructId) {
        self.depth += 1;
        walk_struct(self, hir, id);
        self.depth -= 1;
    }

    fn visit_comprehension(&mut self, hir: &HirArena, id: HirComprehensionId) {
        let outer = self.depth;
        let comp = hir.comprehension(id);
        for &clause in hir.clause_list(comp.clauses) {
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
        self.bodies.push((comp.span, hir.expr(comp.body).span()));
        self.visit_expr(hir, comp.body);
        self.depth = outer;
        if let Some(fallback) = &comp.fallback {
            self.visit_expr(hir, fallback.body);
        }
    }
}
