//! Inline the exact values injected during evaluation. Leave the original
//! documents untouched and keep unrelated declarations symbolic.
use std::collections::HashMap;

use rscue_core::{MaterializedValue, Span, Spanned, VecDiagnosticSink};
use rscue_evaluator::embed::EmbeddedValues;
use rscue_parser::{AstArena, AstVisitor, Decl, DeclId, Expr, FieldId, File, StructLit, visit};

use super::super::{rewrite, schema};
use super::{CliError, Sources, cue, plain};

pub(super) fn inline(sources: &mut Sources, values: EmbeddedValues) -> Result<(), CliError> {
    let mut files = HashMap::new();
    for (span, value) in values {
        let literal = match &value {
            MaterializedValue::String(Some(text)) => schema::quoted(text),
            _ => cue(&value, true)?.trim().to_owned(),
        };
        files
            .entry(span.file)
            .or_insert_with(HashMap::new)
            .insert(span, literal);
    }
    for (id, literals) in files {
        let src = sources.text(id);
        let (file, arena) = rscue_parser::parse_file(id, src, &mut VecDiagnosticSink::new());
        let mut edits = Inliner {
            literals,
            edits: vec![],
        };
        edits.visit_file(&arena, &file);
        if !edits.literals.is_empty() {
            return Err(plain(
                "could not locate an evaluated @embed directive in its source file",
            ));
        }
        sources
            .map
            .replace_source(id, rewrite::apply(src, edits.edits)?);
    }
    Ok(())
}

struct Inliner {
    literals: HashMap<Span, String>,
    edits: Vec<(Span, String)>,
}

impl Inliner {
    fn declarations(&mut self, arena: &AstArena, decls: &[DeclId]) {
        let mut slots = vec![];
        let mut other = vec![];
        let mut embeds = vec![];
        for &id in decls {
            let Decl::Attr(attr) = arena.decl(id) else {
                continue;
            };
            let attr = arena.attr(*attr);
            slots.push(attr.span);
            if let Some(literal) = self.literals.remove(&attr.span) {
                // Render an object directly as declarations in its containing struct.
                let body = literal
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&literal);
                embeds.push(body.to_owned());
            } else {
                other.push(arena.str(attr.raw).to_owned());
            }
        }
        if !embeds.is_empty() {
            self.edits
                .extend(slots.into_iter().zip(other.into_iter().chain(embeds)));
        }
    }
}

impl AstVisitor for Inliner {
    fn visit_file(&mut self, arena: &AstArena, file: &File) {
        self.declarations(arena, arena.decl_list(file.decls));
        visit::walk_file(self, arena, file);
    }

    fn visit_struct(&mut self, arena: &AstArena, st: &StructLit) {
        self.declarations(arena, arena.decl_list(st.decls));
        visit::walk_struct(self, arena, st);
    }

    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        let mut terms = Vec::new();
        for &attr in arena.attr_list(field.attrs) {
            let span = arena.attr(attr).span;
            if let Some(literal) = self.literals.remove(&span) {
                self.edits.push((span, String::new()));
                terms.push(literal);
            }
        }
        if !terms.is_empty() {
            let init = arena.expr(field.value);
            let span = init.span();
            let literal = terms.join(" & ");
            if matches!(init, Expr::Ident(n) if arena.str(n.name) == "_") {
                self.edits.push((span, literal));
            } else {
                // Point insertions keep edits to nested embeds disjoint.
                let group = !matches!(init, Expr::Ident(_) | Expr::Struct(_) | Expr::Paren { .. });
                if group {
                    self.edits.push((
                        Span {
                            end: span.start,
                            ..span
                        },
                        "(".to_owned(),
                    ));
                }
                let suffix = if group { ")" } else { "" };
                self.edits.push((
                    Span {
                        start: span.end,
                        ..span
                    },
                    format!("{suffix} & {literal}"),
                ));
            }
        }
        visit::walk_field(self, arena, id);
    }
}
