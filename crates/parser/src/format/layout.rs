use rscue_core::Spanned;
use rustc_hash::{FxHashMap as Map, FxHashSet as Set};

use super::Options;
use crate::{AstArena, Expr, ExprId, FieldId, FieldLabelKind, File};

/// Byte offsets give both the AST and token printer a common coordinate system.
/// A compact set of exceptions keeps formatting independent of arena allocation order.
#[derive(Default)]
pub(super) struct Layout {
    pub unary: Set<u32>,
    pub postfix: Set<u32>,
    pub tight: Set<u32>,
    pub alias: Set<u32>,
    pub imports: Set<u32>,
    pub top_level: Set<u32>,
    pub paragraph: Set<u32>,
    pub interpolation: Map<u32, u32>,
    pub values: Map<u32, (u32, usize)>,
    pub continuations: Map<u32, u32>,
    pub replacements: Map<u32, String>,
    pub lists: Map<u32, bool>,
    pub calls: Set<u32>,
}

impl Layout {
    pub fn new(src: &str, file: &File, arena: &AstArena, options: Options) -> Self {
        let mut layout = Self::default();
        let mut preamble = file.package.is_some();
        for &decl in arena.import_decls(file.imports) {
            let decl = arena.import_decl(decl);
            if preamble {
                layout.paragraph.insert(decl.span.start);
                preamble = false;
            }
            if let Some(span) = decl.lparen {
                layout.imports.insert(span.start);
            }
        }
        for (index, &id) in arena.decl_list(file.decls).iter().enumerate() {
            let offset = arena.decl(id).resolve_span(arena).start;
            layout.top_level.insert(offset);
            if index == 0
                && (file.package.is_some() || !arena.import_decls(file.imports).is_empty())
            {
                layout.paragraph.insert(offset);
            }
        }
        for index in 0..arena.field_count() {
            let field = arena.field(FieldId::from_raw(index as u32));
            let labels = arena.field_labels(field.labels);
            let value = arena.expr(field.value).span();
            if !src[value.start as usize..value.end as usize].contains('\n') {
                layout
                    .values
                    .insert(value.start, (field.span.start, labels.len()));
            }
            if let Some(last) = labels.last()
                && src[last.span.end as usize..value.start as usize].contains('\n')
            {
                layout.continuations.insert(value.start, value.end);
            }
            for label in labels {
                if let Some(alias) = label.postfix_alias
                    && alias.label_alias.is_none()
                    && !src[alias.span.start as usize..alias.span.end as usize].contains('(')
                {
                    let name = alias.value_alias;
                    layout
                        .replacements
                        .insert(name.span.start, format!("({})", arena.str(name.name)));
                }
                if let Some(prefix) = label.prefix_alias
                    && let Some(eq) =
                        src[prefix.span.end as usize..label.span.end as usize].find('=')
                {
                    layout.alias.insert(prefix.span.end + eq as u32);
                }
                if let FieldLabelKind::Interpolation(lit) = label.kind {
                    layout.interpolation.insert(lit.span.start, lit.span.end);
                }
                if options.simplify
                    && let FieldLabelKind::String(lit) = label.kind
                {
                    let name = arena.str(lit.value);
                    if plain_identifier(name) {
                        layout.replacements.insert(lit.span.start, name.to_owned());
                    }
                }
            }
        }
        for index in 0..arena.expr_count() {
            match arena.expr(ExprId::from_raw(index as u32)) {
                Expr::Unary { op_span, .. } => {
                    layout.unary.insert(op_span.start);
                }
                Expr::Postfix { op_span, .. } => {
                    layout.postfix.insert(op_span.start);
                }
                Expr::Alias { eq_span, .. } => {
                    layout.alias.insert(eq_span.start);
                }
                Expr::List(list) => {
                    let mut elements = arena
                        .expr_list(list.elems)
                        .iter()
                        .map(|&id| arena.expr(id).span().end)
                        .chain(list.ellipsis.map(|e| e.span.end))
                        .peekable();
                    let mut commas = false;
                    while let Some(end) = elements.next() {
                        let explicit = src[end as usize..].trim_start().starts_with(',');
                        if !explicit && elements.peek().is_some() {
                            // A mixture of implicit and explicit separators uses
                            // implicit separators throughout the multiline list.
                            commas = false;
                            break;
                        }
                        commas |= explicit;
                    }
                    layout.lists.insert(list.span.start, commas);
                }
                Expr::Interpolation(lit) => {
                    layout.interpolation.insert(lit.span.start, lit.span.end);
                    // Only remove whitespace immediately inside the syntactic
                    // interpolation delimiters. Keep literal bytes untouched.
                    let start = lit.span.start as usize;
                    let end = lit.span.end as usize;
                    let mut cursor = start;
                    let mut replacement = String::new();
                    for part in arena.interp_parts(lit.parts) {
                        let crate::InterpPart::Expr { span, .. } = part else {
                            continue;
                        };
                        let left = &src[cursor..span.start as usize];
                        let right = &src[span.end as usize..end];
                        let trimmed = left.trim_end_matches([' ', '\t']);
                        replacement.push_str(if trimmed.ends_with('(') {
                            trimmed
                        } else {
                            left
                        });
                        replacement.push_str(&src[span.start as usize..span.end as usize]);
                        let trimmed = right.trim_start_matches([' ', '\t']);
                        cursor = if trimmed.starts_with(')') {
                            end - trimmed.len()
                        } else {
                            span.end as usize
                        };
                    }
                    replacement.push_str(&src[cursor..end]);
                    if replacement != src[start..end] {
                        layout.replacements.insert(lit.span.start, replacement);
                    }
                }
                Expr::Binary {
                    lhs,
                    rhs,
                    op,
                    op_span,
                    ..
                } => {
                    let right = arena.expr(*rhs).span();
                    if src[op_span.end as usize..right.start as usize].contains('\n') {
                        layout.continuations.insert(right.start, right.end);
                    }
                    for child in [*lhs, *rhs] {
                        if let Expr::Binary {
                            op: nested,
                            op_span,
                            ..
                        } = arena.expr(child)
                            && nested.precedence() >= 6
                            && nested.precedence() > op.precedence()
                        {
                            layout.tight.insert(op_span.start);
                        }
                    }
                }
                Expr::Call { func, args, .. } => {
                    let end = arena.expr(*func).span().end;
                    if let Some(open) = src[end as usize..].find('(') {
                        layout.calls.insert(end + open as u32);
                    }
                    if arena.expr_list(*args).len() <= 1 {
                        continue;
                    }
                    for id in arena.expr_list(*args) {
                        layout.compact_expression(arena, *id);
                    }
                }
                Expr::Index { index, .. } => layout.compact_expression(arena, *index),
                Expr::Slice { low, high, .. } => {
                    for id in [*low, *high].into_iter().flatten() {
                        layout.compact_expression(arena, id);
                    }
                }
                _ => {}
            }
        }
        layout
    }

    fn compact_expression(&mut self, arena: &AstArena, id: ExprId) {
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            if let Expr::Binary {
                op,
                lhs,
                rhs,
                op_span,
                ..
            } = arena.expr(id)
                && op.precedence() >= 6
                && self.tight.insert(op_span.start)
            {
                pending.extend([*lhs, *rhs]);
            }
        }
    }
}

fn plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '$')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}
