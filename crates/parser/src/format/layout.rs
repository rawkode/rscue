use rscue_core::{Idx, Spanned};
use rustc_hash::{FxHashMap as Map, FxHashSet as Set};

use super::Options;
use crate::{
    AstArena, Comprehension, Decl, DeclId, EmbeddingKind, Expr, ExprId, FallbackKind, FieldId,
    FieldLabelKind, File, InterpLit, InterpPart, Stmt, StmtId,
};

/// Byte offsets give both the AST and token printer a common coordinate system.
/// Most tokens use the default spacing. These offsets identify exceptions.
#[derive(Default)]
pub(super) struct Layout {
    pub unary: Set<u32>,
    pub postfix: Set<u32>,
    pub tight: Set<u32>,
    pub spaced_colons: Set<u32>,
    pub alias: Set<u32>,
    pub imports: Set<u32>,
    pub top_level: Set<u32>,
    pub paragraph: Set<u32>,
    pub interpolation: Map<u32, InterpLit>,
    pub values: Map<u32, (u32, usize)>,
    pub continuations: Map<u32, u32>,
    pub replacements: Map<u32, String>,
    pub lists: Map<u32, bool>,
    pub calls: Set<u32>,
    pub for_keys: Set<u32>,
    pub open_breaks: Set<u32>,
    pub indents: Set<u32>,
    pub section_after: Set<u32>,
}

impl Layout {
    pub fn new(src: &str, file: &File, arena: &AstArena, options: Options) -> Self {
        let mut layout = Self::default();
        let unquotable = options
            .simplify
            .then(|| super::labels::unquotable(file, arena));
        let mut preamble = file.package.is_some();
        if file.package.is_none()
            && let Some(&id) = arena.attr_list(file.attrs).last()
        {
            layout.section_after.insert(arena.attr(id).span.end);
        }
        if let Some(&id) = arena.import_decls(file.imports).last() {
            layout.section_after.insert(arena.import_decl(id).span.end);
        }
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
        for index in 0..arena.stmt_count() {
            if let Stmt::For(clause) = arena.stmt(StmtId::from_raw(index as u32))
                && let Some(key) = clause.key
            {
                layout.for_keys.insert(key.span.start);
            }
        }
        for index in 0..arena.decl_count() {
            let decl = arena.decl(DeclId::from_raw(index as u32));
            if !matches!(decl, Decl::Field(_)) {
                layout.section_after.insert(decl.resolve_span(arena).end);
            }
            if let Decl::Embedding(embedding) = decl
                && let EmbeddingKind::Comprehension(comp) = &embedding.kind
            {
                layout.fallback(comp);
            }
        }
        for index in 0..arena.field_count() {
            let field = arena.field(FieldId::from_raw(index as u32));
            let labels = arena.field_labels(field.labels);
            if let Some(first) = labels.first()
                && let FieldLabelKind::Ident(id) = first.kind
                && (arena.str(id.name).starts_with('#') || arena.str(id.name).starts_with("_#"))
            {
                layout.section_after.insert(field.span.end);
            }
            let value = arena.expr(field.value).span();
            let value_src = &src[value.start as usize..value.end as usize];
            if matches!(arena.expr(field.value), Expr::Interpolation(_))
                || !value_src.contains('\n')
                || (value_src.starts_with(['{', '['])
                    && value_src[1..].trim_start().starts_with(['}', ']']))
            {
                layout
                    .values
                    .insert(value.start, (field.span.start, labels.len()));
            }
            if let Some(last) = labels.last()
                && src[last.span.end as usize..value.start as usize].contains('\n')
            {
                layout.continuations.insert(value.start, value.end);
            }
            for pair in labels.windows(2) {
                let a = pair[0].span.end;
                let b = pair[1].span.start;
                if !options.simplify && src[a as usize..b as usize].contains('\n') {
                    layout.continuations.insert(b, value.end);
                }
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
                    layout.interpolation.insert(lit.span.start, lit);
                }
                if options.simplify
                    && let FieldLabelKind::String(lit) = label.kind
                {
                    let name = arena.str(lit.value);
                    if unquotable
                        .as_ref()
                        .is_some_and(|set| set.contains(&lit.span.start))
                    {
                        layout.replacements.insert(lit.span.start, name.to_owned());
                    }
                }
            }
        }
        // The parser allocates operands before their parents. A reverse
        // pass propagates nesting without recursion or repeated tree walks.
        let mut depth = vec![0usize; arena.expr_count()];
        for index in (0..arena.expr_count()).rev() {
            let level = depth[index];
            let expr = arena.expr(ExprId::from_raw(index as u32));
            match expr {
                Expr::Comprehension(comp) => layout.fallback(comp),
                Expr::Unary { op_span, expr, .. } => {
                    layout.unary.insert(op_span.start);
                    depth[expr.index()] = level;
                }
                Expr::Postfix { op_span, expr, .. } => {
                    layout.postfix.insert(op_span.start);
                    depth[expr.index()] = level;
                }
                Expr::Selector { base, .. } => depth[base.index()] = level,
                Expr::Paren { inner, .. } => depth[inner.index()] = level.saturating_sub(1),
                Expr::Alias { eq_span, .. } => {
                    layout.alias.insert(eq_span.start);
                }
                Expr::Struct(st) => {
                    if arena.decl_list(st.decls).windows(2).any(|pair| {
                        let a = arena.decl(pair[0]).resolve_span(arena).end;
                        let b = arena.decl(pair[1]).resolve_span(arena).start;
                        src[a as usize..b as usize].contains('\n')
                    }) {
                        layout.indents.insert(st.span.start);
                    }
                    // A field label between two openers needs its own line
                    // when the value spans multiple lines.
                    if let Some(&first) = arena.decl_list(st.decls).first()
                        && let Decl::Field(field) = arena.decl(first)
                        && let value = arena.expr(arena.field(*field).value)
                        && matches!(value, Expr::List(_) | Expr::Struct(_))
                        && !layout.values.contains_key(&value.span().start)
                    {
                        layout.open_breaks.insert(st.span.start);
                    }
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
                    layout.interpolation.insert(lit.span.start, *lit);
                    for part in arena.interp_parts(lit.parts) {
                        if let InterpPart::Expr { expr, .. } = part {
                            depth[expr.index()] = level + 1;
                        }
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
                    // Same-precedence chains share their parent's spacing.
                    let chain = matches!(arena.expr(*lhs), Expr::Binary { op: nested, .. }
                        if nested.precedence() == op.precedence());
                    depth[lhs.index()] = level + usize::from(!chain);
                    depth[rhs.index()] = level + 1;
                    if level > 0 && op.precedence() >= 6 {
                        // Joining a sign to the operator can change the token.
                        let rhs = &src[right.start as usize..right.end as usize];
                        if !matches!(
                            (op.symbol(), rhs.as_bytes().first()),
                            ("+", Some(b'+')) | ("-", Some(b'-')) | ("/", Some(b'*'))
                        ) {
                            layout.tight.insert(op_span.start);
                        }
                    }
                }
                Expr::Call { func, args, .. } => {
                    let end = arena.expr(*func).span().end;
                    if let Some(open) = src[end as usize..].find('(') {
                        layout.calls.insert(end + open as u32);
                    }
                    let args = arena.expr_list(*args);
                    let child_level = level + usize::from(args.len() > 1);
                    depth[func.index()] = child_level;
                    for id in args {
                        depth[id.index()] = child_level;
                    }
                }
                Expr::Index { index, .. } => depth[index.index()] = level + 1,
                Expr::Slice { low, high, .. } => {
                    for id in [*low, *high].into_iter().flatten() {
                        depth[id.index()] = level + 1;
                    }
                    if level == 0
                        && let (Some(lo), Some(hi)) = (*low, *high)
                        && [lo, hi]
                            .iter()
                            .any(|&id| matches!(arena.expr(id), Expr::Binary { .. }))
                    {
                        let left = arena.expr(lo).span().end;
                        let right = arena.expr(hi).span().start;
                        if let Some(offset) = src[left as usize..right as usize].find(':') {
                            layout.spaced_colons.insert(left + offset as u32);
                        }
                    }
                }
                _ => {}
            }
        }
        layout
    }

    fn fallback(&mut self, comp: &Comprehension) {
        if let Some(clause) = comp.fallback
            && clause.kind == FallbackKind::Fallback
        {
            self.replacements
                .insert(clause.span.start, "otherwise".to_owned());
        }
    }
}
