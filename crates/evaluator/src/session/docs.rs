//! Associate field documentation with the innermost label of shorthand
//! declarations. Keep the source position through unification and selection.
use std::sync::Arc;

use rscue_core::{FieldDoc, Span, Spanned};
use rscue_hir::{HirArena, HirExprId, ScopeKind};
use rscue_parser::{AstArena, AstVisitor, FieldId, File, visit};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::graph::{ConjunctSource, EvalArena, VertexId};

#[derive(Debug, Default)]
pub(crate) struct FieldDocs(FxHashMap<HirExprId, (Span, Arc<FieldDoc>)>);

impl FieldDocs {
    pub(crate) fn for_field(&self, arena: &EvalArena, field: VertexId) -> Option<Arc<FieldDoc>> {
        if self.0.is_empty() {
            return None;
        }
        let mut docs = SmallVec::<[_; 2]>::new();
        for c in &arena.vertex(field).conjuncts {
            if let ConjunctSource::Expr(expr) = c.source
                && let Some((decl, doc)) = self.0.get(&expr)
            {
                docs.push((c.env, *decl, doc));
            }
        }
        // Report local declarations first, then documentation inherited
        // through references, keeping declaration order within each group.
        match docs.as_slice() {
            [] => return None,
            [(_, _, doc)] => return Some(Arc::clone(doc)),
            _ => {
                docs.sort_by_key(|&(env, decl, _)| {
                    let owner = arena.env(env);
                    owner.kind != ScopeKind::PackageRoot
                        && owner.vertex.is_some_and(|v| {
                            !arena.vertex(v).conjuncts.iter().any(|c| {
                                c.span.file == decl.file && c.span.contains_offset(decl.start)
                            })
                        })
                })
            }
        }
        let mut docs = docs.into_iter().map(|(_, _, doc)| doc);
        let first = docs.next()?;
        let mut merged = Arc::clone(first);
        let mut seen = FxHashSet::default();
        seen.insert(first.text.as_str());
        for doc in docs {
            if seen.insert(doc.text.as_str()) {
                let combined = Arc::make_mut(&mut merged);
                combined.text.push_str("\n//\n");
                combined.text.push_str(&doc.text);
            }
        }
        Some(merged)
    }
}

pub(super) type SourceDocs = FxHashMap<Span, Arc<FieldDoc>>;

/// At evaluation time child values may inherit the enclosing field's
/// diagnostic span. Use the original declaration's own expression so a
/// comment on an @embed or reference never leaks down into its children.
pub(super) fn bind(hir: &HirArena, docs: SourceDocs) -> FieldDocs {
    if docs.is_empty() {
        return FieldDocs::default();
    }
    FieldDocs(
        hir.field_values()
            .filter_map(|(span, value)| Some((value, (span, Arc::clone(docs.get(&span)?)))))
            .collect(),
    )
}

pub(super) fn collect(docs: &mut SourceDocs, file: &File, arena: &AstArena, text: &str) {
    if !file.comments.is_empty() {
        Collector { docs, text }.visit_file(arena, file);
    }
}

struct Collector<'a> {
    docs: &'a mut SourceDocs,
    text: &'a str,
}

impl AstVisitor for Collector<'_> {
    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        if let Some(label) = arena.field_labels(field.labels).last()
            && let Some(doc) = FieldDoc::before(self.text, field.span.start)
        {
            let span = label.span.merge(arena.expr(field.value).span());
            self.docs.insert(span, Arc::new(doc));
        }
        visit::walk_field(self, arena, id);
    }
}
