//! Structural changes that need new syntax spans before token layout.
use rscue_core::Span;

use crate::{
    AstArena, Comment, Decl, DeclId, Expr, ExprId, Field, FieldConstraint, FieldId, FieldLabel,
    FieldLabelKind, File, Stmt, StmtId,
};

type Edit = (u32, u32, String);

pub(super) fn rewrite(src: &str, file: &File, arena: &AstArena, simplify: bool) -> Option<String> {
    if !simplify && file.comments.is_empty() {
        return None;
    }
    let comments = arena.comments(file.comments);
    let mut edits = Vec::new();
    let string_bound = simplify && binds_string(arena, file);
    if simplify {
        for i in 0..arena.expr_count() {
            let Expr::Struct(st) = arena.expr(ExprId::from_raw(i as u32)) else {
                continue;
            };
            if !st.closed_hash {
                order_marker(src, comments, arena, st, string_bound, &mut edits);
            }
        }
    }
    for i in 0..arena.field_count() {
        let field = arena.field(FieldId::from_raw(i as u32));
        let labels = arena.field_labels(field.labels);
        // Own-line documentation in the middle of a chain belongs to
        // the following label. Show the intervening struct explicitly.
        for pair in labels.windows(2) {
            let end = pair[1].span.start as usize;
            let gap = &src[pair[0].span.end as usize..end];
            if let Some(after) = gap.trim_start().strip_prefix(':')
                && after.trim_start().starts_with("//")
                && after[..after.len() - after.trim_start().len()].contains('\n')
            {
                let at = (end - after.len()) as u32;
                edits.push((at, at, " {".to_owned()));
                edits.push((field.span.end, field.span.end, "\n}".to_owned()));
            } else if simplify && gap.trim() == ":" && gap.contains('\n') {
                edits.push((pair[0].span.end, pair[1].span.start, ": ".to_owned()));
            }
        }
        if simplify {
            if let Some(span) = open_field(arena, comments, field, string_bound) {
                let marker = if labels.len() > 1 { "{...}" } else { "..." };
                edits.push((span.start, span.end, marker.to_owned()));
            }
            for &label in labels {
                if let Some(pattern) = pattern(arena, label)
                    && let Expr::String(lit) = pattern
                    && !contains_comment(comments, label.span)
                {
                    let raw = &src[lit.span.start as usize..lit.span.end as usize];
                    if raw.starts_with('"') && !raw.contains('\n') {
                        edits.push((label.span.start, label.span.end, format!("{raw}?")));
                    }
                }
            }
            inline(src, comments, arena, field, string_bound, &mut edits);
        }
    }
    if edits.is_empty() {
        return None;
    }
    // Insertions at a boundary precede the next replacement. A marker
    // moved with its surrounding whitespace consumes its own label edit.
    edits.sort_by_key(|&(start, end, _)| (start, start != end, std::cmp::Reverse(end)));
    let mut out = String::with_capacity(src.len());
    let mut cursor = 0;
    for (start, end, text) in edits {
        if (start as usize) < cursor && end as usize <= cursor {
            continue;
        }
        out.push_str(src.get(cursor..start as usize)?);
        out.push_str(&text);
        cursor = end as usize;
    }
    out.push_str(&src[cursor..]);
    Some(out)
}

fn pattern(arena: &AstArena, label: FieldLabel) -> Option<&Expr> {
    if let FieldLabelKind::Pattern(id) = label.kind
        && label.constraint == FieldConstraint::None
        && label.prefix_alias.is_none()
        && label.postfix_alias.is_none()
    {
        Some(arena.expr(id))
    } else {
        None
    }
}

fn contains_comment(comments: &[Comment], span: Span) -> bool {
    let i = comments.partition_point(|c| c.span.start < span.start);
    comments.get(i).is_some_and(|c| c.span.start < span.end)
}

fn inline(
    src: &str,
    comments: &[Comment],
    arena: &AstArena,
    field: &Field,
    string_bound: bool,
    edits: &mut Vec<Edit>,
) {
    let Expr::Struct(st) = arena.expr(field.value) else {
        return;
    };
    let &[decl] = arena.decl_list(st.decls) else {
        return;
    };
    let Decl::Field(inner) = arena.decl(decl) else {
        return;
    };
    let child = arena.field(*inner);
    if st.closed_hash
        || !field.attrs.is_empty()
        || !child.attrs.is_empty() && arena.field_labels(child.labels).len() == 1
        || open_field(arena, comments, child, string_bound).is_some()
        || docs_start(src, comments, field.span.start) != field.span.start
        || contains_comment(
            comments,
            Span {
                end: child.span.start,
                ..st.span
            },
        )
        || contains_comment(
            comments,
            Span {
                start: child.span.end,
                ..st.span
            },
        )
    {
        return;
    }
    edits.push((st.span.start, child.span.start, String::new()));
    edits.push((child.span.end, st.span.end, String::new()));
}

// A pattern on an identifier named string can refer to a field, import,
// alias or binder. Only convert it when no such name exists in the file.
fn binds_string(arena: &AstArena, file: &File) -> bool {
    let named = |id: crate::Ident| arena.str(id.name) == "string";
    for &import in arena.import_decls(file.imports) {
        for &id in arena.import_specs(arena.import_decl(import).specs) {
            let spec = arena.import_spec(id);
            if let Some(alias) = spec.alias {
                if named(alias) {
                    return true;
                }
            } else if spec.pkg_qualifier.map_or_else(
                || {
                    arena
                        .str(spec.path)
                        .rsplit('/')
                        .next()
                        .is_some_and(|s| s.split('@').next() == Some("string"))
                },
                |id| arena.str(id) == "string",
            ) {
                return true;
            }
        }
    }
    for i in 0..arena.field_count() {
        let field = arena.field(FieldId::from_raw(i as u32));
        for label in arena.field_labels(field.labels) {
            if matches!(label.kind, FieldLabelKind::Ident(id) if named(id))
                || label.prefix_alias.is_some_and(named)
                || label
                    .postfix_alias
                    .is_some_and(|a| named(a.value_alias) || a.label_alias.is_some_and(named))
            {
                return true;
            }
        }
    }
    for i in 0..arena.expr_count() {
        if let Expr::Alias { name, .. } = arena.expr(ExprId::from_raw(i as u32))
            && named(*name)
        {
            return true;
        }
    }
    for i in 0..arena.decl_count() {
        if let Decl::Let(decl) = arena.decl(DeclId::from_raw(i as u32))
            && named(decl.name)
        {
            return true;
        }
    }
    (0..arena.stmt_count()).any(|i| match arena.stmt(StmtId::from_raw(i as u32)) {
        Stmt::For(f) => f.key.is_some_and(named) || named(f.value),
        Stmt::Let(l) => named(l.name),
        Stmt::Try(t) => t.binding.is_some_and(|(id, _)| named(id)),
        Stmt::If(_) => false,
    })
}

fn open_field(
    arena: &AstArena,
    comments: &[Comment],
    field: &Field,
    string_bound: bool,
) -> Option<Span> {
    let &label = arena.field_labels(field.labels).last()?;
    let Expr::Ident(id) = pattern(arena, label)? else {
        return None;
    };
    if arena.str(id.name) != "_" && (string_bound || arena.str(id.name) != "string") {
        return None;
    }
    let span = Span {
        start: label.span.start,
        ..field.span
    };
    if field.attrs.is_empty()
        && !contains_comment(comments, span)
        && matches!(arena.expr(field.value), Expr::Ident(v) if arena.str(v.name) == "_")
    {
        Some(span)
    } else {
        None
    }
}

/// A comment preceding a declaration without a blank line documents that
/// declaration. Other comments in the gap stay with the preceding item.
fn docs_start(src: &str, comments: &[Comment], mut pos: u32) -> u32 {
    let end = comments.partition_point(|c| c.span.end <= pos);
    for c in comments[..end].iter().rev() {
        let gap = &src[c.span.end as usize..pos as usize];
        if !gap.trim().is_empty()
            || gap.matches('\n').count() != 1
            || !src[..c.span.start as usize]
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            break;
        }
        pos = c.span.start;
    }
    pos
}

/// Keep one marker after the other declarations. Only splice the marker
/// spans and their separators, so edits inside retained fields still apply.
fn order_marker(
    src: &str,
    comments: &[Comment],
    arena: &AstArena,
    st: &crate::StructLit,
    string_bound: bool,
    edits: &mut Vec<Edit>,
) {
    let decls = arena.decl_list(st.decls);
    let is_marker = |id| match arena.decl(id) {
        Decl::Ellipsis(e) => e.ty.is_none(),
        Decl::Field(id) => {
            let f = arena.field(*id);
            arena.field_labels(f.labels).len() == 1
                && open_field(arena, comments, f, string_bound).is_some()
        }
        _ => false,
    };
    if !decls.iter().copied().any(is_marker) {
        return;
    }
    let first = st.span.start + 1;
    let limit = st.span.end - 1;
    let mut last = first;
    let mut prev = first;
    let mut docs = String::new();
    let mut post = String::new();
    let mut multiline = false;
    let mut kept = 0;
    let mut has_comments = false;
    let mut after_comment = false;
    let mut after_section = false;
    let mut first_newline = false;
    for (i, &id) in decls.iter().enumerate() {
        let span = arena.decl(id).resolve_span(arena);
        let before = if i == 0 {
            first
        } else {
            docs_start(src, comments, span.start)
        };
        let next = decls.get(i + 1).map_or(limit, |&id| {
            docs_start(src, comments, arena.decl(id).resolve_span(arena).start)
        });
        let end = comments[..comments.partition_point(|c| c.span.end <= next)]
            .last()
            .map_or(span.end, |c| span.end.max(c.span.end));
        let prefix = &src[before as usize..span.start as usize];
        let suffix = &src[span.end as usize..end as usize];
        has_comments |= prefix.contains("//")
            || !suffix.is_empty()
                && (!matches!(arena.decl(id), Decl::Ellipsis(_))
                    || !suffix
                        .trim_start_matches([',', ' ', '\t'])
                        .starts_with('\n'));
        if is_marker(id) {
            if prefix.contains("//") {
                if !docs.is_empty() {
                    docs.push('\n');
                }
                docs.push_str(prefix.trim());
            }
            if !suffix.is_empty() {
                let tail = suffix.trim_start_matches([',', ' ', '\t']);
                if !tail.starts_with('\n') {
                    post.push(if post.is_empty() { ' ' } else { '\n' });
                }
                post.push_str(tail);
            }
            edits.push((prev, end, String::new()));
        } else {
            let sep = &src[prev as usize..before as usize];
            if kept == 0 {
                first_newline = sep.contains('\n') || prefix.contains('\n');
                if i > 0 && !first_newline && !sep.is_empty() {
                    edits.push((prev, before, String::new()));
                }
            } else if !sep.contains('\n') && (after_comment || !docs.is_empty()) {
                edits.push((prev, before, "\n".to_owned()));
                multiline = true;
            } else {
                multiline |= sep.contains('\n');
            }
            after_comment = !suffix.is_empty();
            after_section = suffix
                .split_once("//")
                .is_some_and(|(gap, _)| gap.matches('\n').nth(1).is_some());
            kept += 1;
            last = end;
        }
        prev = end;
    }
    let mut text = String::new();
    if kept > 0 {
        text.push_str(if multiline || has_comments || kept == 1 && first_newline {
            "\n"
        } else {
            ", "
        });
    }
    if kept == 0 && has_comments {
        text.push('\n');
    }
    if !docs.is_empty() {
        if after_section {
            text.push('\n');
        }
        text.push_str(&docs);
        text.push('\n');
    }
    text.push_str("...");
    text.push_str(&post);
    if !post.is_empty() {
        // A relocated line comment must end before any trailing comma or closing brace.
        text.push('\n');
        edits.push((prev, limit, String::new()));
    }
    if kept > 0 && !first_newline && has_comments {
        edits.push((first, first, "\n".to_owned()));
    }
    edits.push((last, last, text));
}
