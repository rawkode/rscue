//! A selection can share a package with computations that cannot be
//! expressed in either dialect. Translate only its potential inputs.
//! Final lexical linking and pruning happen after each shape is known.
use std::collections::{BTreeMap, BTreeSet};

use rscue_parser::{AstArena, AstVisitor, Decl, DeclId, Expr, ExprId, FieldLabelKind, visit};

pub(super) struct Source<'a> {
    pub arena: AstArena,
    pub decls: Vec<DeclId>,
    pub text: &'a str,
}

#[derive(Default)]
struct Names(Vec<String>);

impl AstVisitor for Names {
    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        if let Expr::Ident(name) = arena.expr(id) {
            self.0.push(arena.str(name.name).to_owned());
        } else {
            visit::walk_expr(self, arena, id);
        }
    }
}

/// Group every declaration of a label, including contributions from later
/// files. Scan each reachable expression once even for recursive schemas.
pub(super) fn inputs(
    files: &[Source<'_>],
    arena: &AstArena,
    selection: ExprId,
) -> BTreeSet<String> {
    let mut fields = BTreeMap::<&str, Vec<(&AstArena, ExprId)>>::new();
    for file in files {
        let arena = &file.arena;
        for &decl in &file.decls {
            let Decl::Field(id) = arena.decl(decl) else {
                continue;
            };
            let field = arena.field(*id);
            let name = match arena.field_labels(field.labels)[0].kind {
                FieldLabelKind::Ident(id) => arena.str(id.name),
                FieldLabelKind::String(lit) => arena.str(lit.value),
                _ => continue,
            };
            fields.entry(name).or_default().push((arena, field.value));
        }
    }
    let mut pending = Names::default();
    let mut needed = BTreeSet::new();
    pending.visit_expr(arena, selection);
    while let Some(name) = pending.0.pop() {
        if let Some(expressions) = fields.remove(name.as_str()) {
            needed.insert(name);
            for (arena, id) in expressions {
                pending.visit_expr(arena, id);
            }
        }
    }
    needed
}
