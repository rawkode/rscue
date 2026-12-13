//! Record the path of a simple expression selector while its resolved HIR
//! and the source declarations are both available. Do not evaluate anything.
use rscue_core::{
    DiagnosticSink, FileId, IdxRange, LabelId, Severity, Span, Spanned, VecDiagnosticSink,
    diag::push_field,
};
use rscue_hir::{HirArena, HirExpr, HirExprId, ResolvedRef};
use rscue_parser::{
    CueParser, Parser, ParserConfig,
    ast::{AstArena, Decl, Expr, Field, FieldConstraint, FieldLabel, FieldLabelKind, File, Ident},
};
use smallvec::SmallVec;

use crate::graph::{ConjunctSource, EvalArena, VertexId, VertexValue};
use crate::value_view::Selection;

enum Step<'a> {
    Field(LabelId),
    String(&'a str),
    Index(usize),
}

pub(super) struct Origin {
    pub target: VertexId,
    pub location: Selection,
}

pub(super) fn origin(
    arena: &EvalArena,
    hir: &HirArena,
    root: VertexId,
    selection: VertexId,
) -> Option<Origin> {
    let expr = single_expression(arena, selection)?;
    let (at, path, shared) = trace(arena, hir, root, expr, false)?;
    let shared_path = shared
        .then(|| trace(arena, hir, root, expr, true))
        .flatten()
        .map(|(_, resolved, _)| resolved)
        .filter(|resolved| resolved != &path);
    let v = arena.vertex(at);
    let span = v
        .conjuncts
        .iter()
        .find_map(|c| match c.source {
            ConjunctSource::Expr(e) => Some(hir.expr(e).span()),
            _ => None,
        })
        .unwrap_or(v.span);
    Some(Origin {
        target: at,
        location: Selection {
            path,
            shared_path,
            span,
        },
    })
}

fn single_expression(arena: &EvalArena, id: VertexId) -> Option<HirExprId> {
    let [c] = &arena.vertex(id).conjuncts[..] else {
        return None;
    };
    match c.source {
        ConjunctSource::Expr(expr) => Some(expr),
        _ => None,
    }
}

// Steps are pushed in reverse order and consumed from the back. An alias
// expands before the remaining suffix of the user's selection.
fn push_steps<'a>(
    hir: &'a HirArena,
    mut expr: HirExprId,
    steps: &mut SmallVec<[Step<'a>; 4]>,
) -> Option<u16> {
    loop {
        match hir.expr(expr) {
            HirExpr::Ref {
                reference: ResolvedRef::Field { label, depth },
                ..
            } => {
                steps.push(Step::Field(*label));
                return Some(*depth);
            }
            HirExpr::Selector { base, label, .. } => {
                steps.push(Step::Field(*label));
                expr = *base;
            }
            HirExpr::Index { base, index, .. } => {
                steps.push(match hir.expr(*index) {
                    HirExpr::String { value, .. } => Step::String(hir.str(*value)),
                    HirExpr::Int { value, .. } => Step::Index(value.to_i64()?.try_into().ok()?),
                    _ => return None,
                });
                expr = *base;
            }
            _ => return None,
        }
    }
}

/// A field with multiple conjuncts owns its conflict. A field whose only
/// declaration is a reference shares the conflict with its target. Keep the
/// spelling requested by the caller for incompleteness diagnostics.
fn trace(
    arena: &EvalArena,
    hir: &HirArena,
    root: VertexId,
    expr: HirExprId,
    follow: bool,
) -> Option<(VertexId, String, bool)> {
    let mut steps = SmallVec::new();
    push_steps(hir, expr, &mut steps)?;
    let mut path = String::new();
    let mut at = root;
    let mut shared = false;
    let mut parents = SmallVec::<[_; 4]>::new();
    let mut visited = rustc_hash::FxHashSet::default();
    while let Some(step) = steps.pop() {
        if follow {
            parents.push((at, path.len()));
        }
        at = match (&arena.vertex(at).value, step) {
            (VertexValue::Struct(s), Step::Field(label)) => {
                rscue_core::diag::push_label(&mut path, hir.label(label), label.kind());
                s.get_field(label)?.value
            }
            (VertexValue::Struct(s), Step::String(key)) => {
                push_field(&mut path, key);
                s.fields
                    .iter()
                    .find(|f| f.label.is_regular() && hir.label(f.label) == key)?
                    .value
            }
            (VertexValue::List(l), Step::Index(i)) => {
                use std::fmt::Write;
                let _ = write!(path, ".{i}");
                *l.elems.get(i)?
            }
            _ => return None,
        };

        let Some(expr) = single_expression(arena, at) else {
            continue;
        };
        if !matches!(
            hir.expr(expr),
            HirExpr::Ref {
                reference: ResolvedRef::Field { .. },
                ..
            } | HirExpr::Selector { .. }
                | HirExpr::Index { .. }
        ) {
            continue;
        }
        shared = true;
        if !follow {
            continue;
        }
        let len = steps.len();
        let Some(depth) = push_steps(hir, expr, &mut steps) else {
            steps.truncate(len);
            continue;
        };
        if !visited.insert(at) {
            return None;
        }
        let base = parents.len().checked_sub(depth as usize + 1)?;
        let (parent, offset) = parents[base];
        parents.truncate(base);
        at = parent;
        path.truncate(offset);
    }
    Some((at, path, shared))
}

/// A selector passed through EvalOptions historically returned ExprPath on
/// parse errors. Batch callers instead need the source spans for every error.
pub(super) struct Request<'a> {
    pub expressions: &'a [String],
    pub roots: &'a [usize],
    report_syntax: bool,
    pub source_name: &'static str,
    pub embeds: Option<&'a mut crate::embed::EmbeddedValues>,
}

impl<'a> Request<'a> {
    pub fn single(options: &'a super::EvalOptions, roots: &'a [usize]) -> Self {
        Self {
            expressions: options.expression.as_slice(),
            roots,
            embeds: None,
            source_name: "<eval-expr>",
            report_syntax: false,
        }
    }

    pub fn batch(expressions: &'a [String], roots: &'a [usize]) -> Self {
        Self {
            expressions,
            roots,
            embeds: None,
            source_name: "<eval-expr>",
            report_syntax: true,
        }
    }

    pub fn schema(options: &'a super::EvalOptions, roots: &'a [usize]) -> Self {
        Self {
            source_name: "<schema-expr>",
            ..Self::single(options, roots)
        }
    }

    /// Bind a standalone expression to a hidden field without reparsing or
    /// modifying its source. Offsets remain relative to the user's expression.
    pub fn parse(
        &self,
        id: FileId,
        expression: &str,
        name: &str,
        config: ParserConfig,
        diagnostics: &mut VecDiagnosticSink,
    ) -> Result<(File, AstArena), super::EvalError> {
        let mut arena = AstArena::with_source_hint(expression.len());
        let mut errors = VecDiagnosticSink::new();
        let mut value =
            CueParser::with_config(config).parse_expr(id, expression, &mut arena, &mut errors);
        let span = Span::new(id, 0, expression.len() as u32);
        if let Some(error) = errors
            .diagnostics()
            .iter()
            .find(|d| d.severity == Severity::Error)
        {
            if !self.report_syntax {
                return Err(super::EvalError::ExprPath {
                    path: expression.to_owned(),
                    message: error.message.clone(),
                });
            }
            // Do not lower a recovered subtree and produce unrelated follow-on errors.
            value = arena.alloc_expr(Expr::Bad(span));
        }
        for error in errors.into_diagnostics() {
            diagnostics.emit(error);
        }
        let ident = Ident {
            name: arena.intern(name),
            span: Span::new(id, 0, 0),
        };
        let labels = arena.alloc_field_labels([FieldLabel {
            kind: FieldLabelKind::Ident(ident),
            prefix_alias: None,
            postfix_alias: None,
            constraint: FieldConstraint::None,
            span: ident.span,
        }]);
        let field = arena.alloc_field(Field {
            labels,
            value,
            attrs: IdxRange::empty(),
            span,
        });
        let decl = arena.alloc_decl(Decl::Field(field));
        let file = File {
            file_id: id,
            attrs: IdxRange::empty(),
            package: None,
            imports: IdxRange::empty(),
            decls: arena.alloc_decl_list([decl]),
            comments: IdxRange::empty(),
            span,
        };
        Ok((file, arena))
    }
}
