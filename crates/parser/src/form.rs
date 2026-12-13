//! Restrictions imposed by form-qualified CUE inputs. Validate syntax
//! before evaluating it so that e.g. `1+2` is rejected in data mode.
use crate::{
    AstArena, AstVisitor, Comprehension, EllipsisDecl, Expr, ExprId, FieldId, FieldLabelKind, File,
    ImportDecl, LetDecl, ListLit, PackageClause, UnaryOp, visit::walk_expr,
};
use rscue_core::{Diagnostic, DiagnosticSink, Span, Spanned};

/// Syntactic forms accepted by CUE file qualifiers. Graph and DAG
/// permit references. Cycle detection is an evaluator operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FileForm {
    Data,
    Graph,
    Dag,
    #[default]
    Schema,
}

impl FileForm {
    /// Parse a qualifier name without the trailing colon.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "data" => Some(Self::Data),
            "graph" => Some(Self::Graph),
            "dag" => Some(Self::Dag),
            "schema" => Some(Self::Schema),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Graph => "graph",
            Self::Dag => "dag",
            Self::Schema => "schema",
        }
    }

    /// Validate the parsed file without reading or parsing its source again.
    pub fn validate(self, file: &File, arena: &AstArena, issues: &mut impl DiagnosticSink) {
        if self != Self::Schema {
            Validator { form: self, issues }.visit_file(arena, file);
        }
    }
}

struct Validator<'a, S> {
    form: FileForm,
    issues: &'a mut S,
}

impl<S: DiagnosticSink> Validator<'_, S> {
    fn reject(&mut self, span: Span, kind: &str) {
        self.issues.emit(Diagnostic::error(
            span,
            format!("{kind} not allowed in {} mode", self.form.name()),
        ));
    }
}

impl<S: DiagnosticSink> AstVisitor for Validator<'_, S> {
    fn visit_package(&mut self, _: &AstArena, package: &PackageClause) {
        if self.form == FileForm::Data {
            self.reject(package.name.span, "references");
        }
    }

    fn visit_import_decl(&mut self, _: &AstArena, decl: &ImportDecl) {
        self.reject(decl.span, "imports");
    }

    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        for label in arena.field_labels(field.labels) {
            match label.kind {
                FieldLabelKind::Ident(name)
                    if arena.str(name.name).starts_with('#')
                        || arena.str(name.name).starts_with("_#") =>
                {
                    self.reject(label.span, "definitions")
                }
                FieldLabelKind::Dynamic(_)
                | FieldLabelKind::Interpolation(_)
                | FieldLabelKind::Pattern(_) => self.reject(label.span, "optional fields"),
                _ => {}
            }
        }
        self.visit_expr(arena, field.value);
    }

    fn visit_ellipsis_decl(&mut self, _: &AstArena, ellipsis: &EllipsisDecl) {
        self.reject(ellipsis.span, "ellipsis");
    }

    fn visit_let_decl(&mut self, arena: &AstArena, decl: &LetDecl) {
        if self.form == FileForm::Data {
            self.reject(decl.span, "references");
        } else {
            self.visit_expr(arena, decl.value);
        }
    }

    fn visit_comprehension(&mut self, _: &AstArena, c: &Comprehension) {
        self.reject(c.span, "expressions");
    }

    fn visit_list(&mut self, arena: &AstArena, list: &ListLit) {
        for &expr in arena.expr_list(list.elems) {
            self.visit_expr(arena, expr);
        }
        if let Some(tail) = list.ellipsis {
            self.reject(tail.span, "ellipsis");
        }
    }

    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        let expr = arena.expr(id);
        let kind = match expr {
            Expr::Ident(_) | Expr::Selector { .. } | Expr::Alias { .. }
                if self.form == FileForm::Data =>
            {
                "references"
            }
            Expr::Unary {
                op: UnaryOp::Default,
                ..
            } => "default values",
            Expr::Unary {
                op: UnaryOp::Neg | UnaryOp::Plus,
                expr,
                ..
            } if matches!(
                arena.expr(*expr),
                Expr::Int(_)
                    | Expr::Float(_)
                    | Expr::String(_)
                    | Expr::Bytes(_)
                    | Expr::Bool { .. }
                    | Expr::Null(_)
            ) =>
            {
                return;
            }
            Expr::Unary {
                op:
                    UnaryOp::Lt
                    | UnaryOp::Le
                    | UnaryOp::Gt
                    | UnaryOp::Ge
                    | UnaryOp::Eq
                    | UnaryOp::Ne
                    | UnaryOp::Match
                    | UnaryOp::NotMatch,
                ..
            } => "constraints",
            Expr::Unary { .. }
            | Expr::Binary { .. }
            | Expr::Index { .. }
            | Expr::Slice { .. }
            | Expr::Call { .. }
            | Expr::Interpolation(_)
            | Expr::Comprehension(_)
            | Expr::Paren { .. } => "expressions",
            _ => return walk_expr(self, arena, id),
        };
        self.reject(expr.span(), kind);
    }
}
