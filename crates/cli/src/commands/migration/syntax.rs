//! Source-span edits keep comments, field attributes and literal contents intact.
//! Only visit reachable expressions: the parser also allocates temporary list
//! expressions for pattern labels, which must never acquire a leading '#'.
use std::collections::{HashMap, HashSet};

use rscue_core::{Span, Spanned};
use rscue_parser::{
    AstArena, AstVisitor, Decl, EmbeddingKind, Expr, ExprId, FieldConstraint, FieldId, FieldLabel,
    FieldLabelKind, File, Ident, Selector, StructLit, format::format_source, visit,
};

use super::{Parsed, Plan, plain, rewrite};
use crate::error::CliError;

type Edits = Vec<(Span, String)>;

/// New alias bindings may not use reserved keywords. Allocate one unused
/// spelling per package so the declaration and its references stay in sync.
#[derive(Default)]
pub(super) struct Names {
    used: HashSet<String>,
    renames: HashMap<String, String>,
}

impl Names {
    pub fn collect(&mut self, arena: &AstArena, file: &File) {
        self.visit_file(arena, file);
    }
    fn register(&mut self, name: &str) {
        if matches!(
            name,
            "for"
                | "if"
                | "in"
                | "let"
                | "try"
                | "else"
                | "fallback"
                | "otherwise"
                | "func"
                | "package"
                | "import"
        ) {
            self.renames.entry(name.to_owned()).or_default();
        }
    }
    pub fn assign(&mut self) {
        for (orig, new) in &mut self.renames {
            for n in 1.. {
                let candidate = format!("{orig}_{n}");
                if !self.used.contains(&candidate) {
                    *new = candidate;
                    break;
                }
            }
        }
    }
    fn alias<'a>(&'a self, name: &'a str) -> &'a str {
        self.renames.get(name).map_or(name, String::as_str)
    }
}

impl AstVisitor for Names {
    fn visit_ident(&mut self, arena: &AstArena, n: Ident) {
        let name = arena.str(n.name);
        if name.contains('_') {
            self.used.insert(name.to_owned());
        }
    }
    fn visit_field_label(&mut self, arena: &AstArena, label: &FieldLabel) {
        if let Some(n) = label.prefix_alias {
            self.register(arena.str(n.name));
        }
        visit::walk_field_label(self, arena, label);
    }
    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        if let Expr::Alias { name, .. } = arena.expr(id) {
            self.register(arena.str(name.name));
        }
        visit::walk_expr(self, arena, id);
    }
}

#[derive(Default)]
struct Uses {
    values: Vec<ExprId>,
    fields: Vec<FieldId>,
    definitions: HashSet<ExprId>,
    patterns: HashSet<ExprId>,
    closed: HashSet<ExprId>,
    shadow: bool,
    shadowed: HashSet<ExprId>,
}

impl AstVisitor for Uses {
    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        self.fields.push(id);
        let field = arena.field(id);
        let labels = arena.field_labels(field.labels);
        if let Some(label) = labels.last()
            && matches!(label.kind, FieldLabelKind::Ident(n) if definition(arena,n))
        {
            let mut val = field.value;
            while let Expr::Alias { value, .. } | Expr::Paren { inner: value, .. } = arena.expr(val)
            {
                val = *value;
            }
            self.definitions.insert(val);
        }
        for label in labels {
            if let FieldLabelKind::Pattern(id) = label.kind {
                self.patterns.insert(id);
            }
        }
        visit::walk_field(self, arena, id);
    }

    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        if let Expr::Call { func, args, .. } = arena.expr(id)
            && matches!(arena.expr(*func), Expr::Ident(n) if arena.str(n.name) == "close")
        {
            self.closed.extend(arena.expr_list(*args));
        }
        let outer = self.shadow;
        if let Expr::Struct(st) = arena.expr(id) {
            self.shadow |= has_self(arena, arena.decl_list(st.decls));
        } else if self.shadow && matches!(arena.expr(id), Expr::Alias { .. }) {
            self.shadowed.insert(id);
        }
        self.values.push(id);
        visit::walk_expr(self, arena, id);
        self.shadow = outer;
    }
}

pub(super) fn shadows_self(arena: &AstArena, file: &File) -> bool {
    has_self(arena, arena.decl_list(file.decls))
}

fn has_self(arena: &AstArena, decls: &[rscue_parser::DeclId]) -> bool {
    decls.iter().any(|&d| match arena.decl(d) {
        Decl::Field(id) => {
            let label = &arena.field_labels(arena.field(*id).labels)[0];
            matches!(label.kind, FieldLabelKind::Ident(n) if arena.str(n.name) == "self")
                || label
                    .prefix_alias
                    .is_some_and(|n| arena.str(n.name) == "self")
                || label
                    .postfix_alias
                    .is_some_and(|n| arena.str(n.value_alias.name) == "self")
        }
        Decl::Let(binding) => arena.str(binding.name.name) == "self",
        _ => false,
    })
}

fn definition(arena: &AstArena, ident: Ident) -> bool {
    let name = arena.str(ident.name);
    name.starts_with('#') || name.starts_with("_#")
}

fn insert(edits: &mut Edits, at: Span, pos: u32, value: impl Into<String>) {
    edits.push((Span::new(at.file, pos, pos), value.into()));
}

fn source(text: &str, span: Span) -> &str {
    &text[span.start as usize..span.end as usize]
}

fn migrate_label(
    arena: &AstArena,
    names: &Names,
    text: &str,
    label: &FieldLabel,
    edits: &mut Edits,
) {
    let mut key = None;
    let value = label.prefix_alias.map(|n| names.alias(arena.str(n.name)));
    if let FieldLabelKind::Pattern(id) = label.kind
        && let Expr::Alias { name, eq_span, .. } = arena.expr(id)
    {
        key = Some(names.alias(arena.str(name.name)));
        edits.push((name.span.merge(*eq_span), String::new()));
    }
    if let Some(n) = label.prefix_alias {
        let prefix = source(text, label.span);
        if let Some(eq) = prefix.find('=') {
            edits.push((
                Span::new(n.span.file, n.span.start, label.span.start + eq as u32 + 1),
                String::new(),
            ));
        }
    }
    let suffix = match (key, value) {
        (Some(k), value) => format!("~({k},{})", value.unwrap_or("_")),
        (None, Some(v)) => format!("~({v})"),
        _ => return,
    };
    let end = label.span.end - u32::from(label.constraint != FieldConstraint::None);
    insert(edits, label.span, end, suffix);
}

fn migrate_alias(
    arena: &AstArena,
    text: &str,
    alias: Ident,
    name: &str,
    value: ExprId,
    shadow: bool,
    edits: &mut Edits,
) {
    let inner = arena.expr(value);
    let span = inner.span();
    let st = match inner {
        Expr::Struct(st) if !st.closed_hash => Some(st),
        _ => None,
    };
    let shadow = shadow || st.is_some_and(|s| has_self(arena, arena.decl_list(s.decls)));
    let binding = format!("let {} = {}", name, if shadow { "__self" } else { "self" });
    let prefix = Span::new(span.file, alias.span.start, span.start);
    if let Some(st) = st {
        edits.push((prefix, String::new()));
        let after = &source(text, span)[1..];
        let prologue = if after
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('\n')
        {
            format!("\n{binding}")
        } else if st.decls.is_empty() {
            binding
        } else {
            format!("{binding}, ")
        };
        insert(edits, span, span.start + 1, prologue);
    } else {
        edits.push((prefix, format!("{{{binding}, ")));
        insert(edits, span, span.end, "}");
    }
}

fn migrate_embeddings(arena: &AstArena, st: &StructLit, in_definition: bool, edits: &mut Edits) {
    let decls = arena.decl_list(st.decls);
    if decls.len() <= 1 {
        return;
    }
    let mut changed = false;
    for &id in decls {
        if let Decl::Embedding(embedding) = arena.decl(id)
            && let EmbeddingKind::Expr(expr) = embedding.kind
            && let Expr::Ident(name)
            | Expr::Selector {
                sel: Selector::Ident(name),
                ..
            } = arena.expr(expr)
            && definition(arena, *name)
        {
            insert(edits, name.span, name.span.end, "...");
            changed = true;
        }
    }
    if changed && !in_definition && !st.closed_hash {
        insert(edits, st.span, st.span.start, "__closeAll(");
        insert(edits, st.span, st.span.end, ")");
    }
}

fn migrate_list(arena: &AstArena, expr: &Expr, closed: bool, edits: &mut Edits) {
    match expr {
        Expr::List(list) if !closed && list.ellipsis.is_none() && !list.closed_hash => {
            insert(edits, list.span, list.span.start, "#");
        }
        Expr::Index { base, .. } | Expr::Slice { base, .. } => {
            let left = arena.expr(*base);
            let span = expr.span();
            if matches!(expr, Expr::Slice { .. })
                && !closed
                && !matches!(left, Expr::String(_) | Expr::Bytes(_))
            {
                insert(edits, span, span.start, "close(");
                insert(edits, span, span.end, ")");
            }
            if matches!(left, Expr::Ident(n) if arena.str(n.name) == "#") {
                edits.push((left.span(), "(#)".to_owned()));
            }
        }
        _ => {}
    }
}

pub(super) fn convert(
    plan: &Plan<'_>,
    input: &Parsed,
    shadow: bool,
    names: &Names,
) -> Result<String, CliError> {
    let arena = &input.arena;
    let file = &input.file;
    let text = input.src.text();
    let mut edits = vec![];
    let mut enabled = HashSet::new();
    let mut attrs = vec![];
    for &id in arena.attr_list(file.attrs) {
        let attr = arena.attr(id);
        if arena.str(attr.name) == "experiment" {
            let names: Vec<_> = arena.str(attr.body).split(',').map(str::trim).collect();
            enabled.extend(names.iter().copied());
            attrs.push((attr.span, names));
        }
    }
    let mut uses = Uses::default();
    uses.visit_file(arena, file);
    let mut added = vec![];
    for &exp in &plan.selected {
        if !enabled.insert(exp) {
            continue;
        }
        let start = edits.len();
        if exp == "aliasv2" {
            for &id in &uses.fields {
                for label in arena.field_labels(arena.field(id).labels) {
                    migrate_label(arena, names, &text, label, &mut edits);
                }
            }
        }
        for &id in &uses.values {
            match (exp, arena.expr(id)) {
                ("aliasv2", Expr::Alias { name, value, .. }) if !uses.patterns.contains(&id) => {
                    migrate_alias(
                        arena,
                        &text,
                        *name,
                        names.alias(arena.str(name.name)),
                        *value,
                        shadow || uses.shadowed.contains(&id),
                        &mut edits,
                    )
                }
                ("aliasv2", Expr::Ident(n)) => {
                    if let Some(new) = names.renames.get(arena.str(n.name)) {
                        edits.push((n.span, new.clone()));
                    }
                }
                ("explicitopen", Expr::Struct(st)) => {
                    migrate_embeddings(arena, st, uses.definitions.contains(&id), &mut edits)
                }
                ("openlists", expr) => {
                    migrate_list(arena, expr, uses.closed.contains(&id), &mut edits)
                }
                _ => {}
            }
        }
        if edits.len() != start && !plan.stable(exp) {
            added.push(exp);
        }
    }
    for (span, mut names) in attrs {
        names.retain(|n| !plan.stable(n));
        names.append(&mut added);
        let replacement = if names.is_empty() {
            String::new()
        } else {
            format!("@experiment({})", names.join(","))
        };
        if source(&text, span) != replacement {
            edits.push((span, replacement));
        }
    }
    if !added.is_empty() {
        insert(
            &mut edits,
            file.span,
            0,
            format!("@experiment({})\n\n", added.join(",")),
        );
    }
    let mut next = if edits.is_empty() {
        text.into_owned()
    } else {
        rewrite::apply(&text, edits)?.trim_start().to_owned()
    };
    if uses.values.iter().any(|&id| {
        matches!(
            arena.expr(id),
            Expr::Binary {
                op: rscue_parser::BinaryOp::Add | rscue_parser::BinaryOp::Mul,
                ..
            }
        )
    }) {
        next = arithmetic::rewrite_lists(&next)?;
    }
    if input.src.text() == next && plan.from != plan.target {
        return Ok(next);
    }
    format_source(&next, plan.options).map_err(|errors| {
        plain(format!(
            "conversion produced invalid syntax: {}",
            errors[0].message
        ))
    })
}

mod arithmetic;
