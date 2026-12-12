//! Legacy list arithmetic. Rewrite innermost operations first so an outer
//! concatenation can incorporate already rewritten operands.
use rscue_core::{FileId, Spanned, VecDiagnosticSink};
use rscue_parser::{AstArena, AstVisitor, BinaryOp, Expr, ExprId, File};

use super::{CliError, Edits, Uses, insert, plain, rewrite, source};

pub(super) fn rewrite_lists(text: &str) -> Result<String, CliError> {
    let mut diags = VecDiagnosticSink::new();
    let (file, arena) = rscue_parser::parse_file(FileId::new(0), text, &mut diags);
    if !diags.diagnostics().is_empty() {
        return Err(plain("cannot rewrite malformed list operation"));
    }
    let mut uses = Uses::default();
    uses.visit_file(&arena, &file);
    let mut edits = vec![];
    let mut ops = vec![];
    let mut list_name = None;
    for &decl in arena.import_decls(file.imports) {
        for &spec in arena.import_specs(arena.import_decl(decl).specs) {
            let import = arena.import_spec(spec);
            if arena.str(import.path) == "list" {
                list_name = Some(import.alias.map_or("list", |a| arena.str(a.name)));
            }
        }
    }
    let name = list_name.unwrap_or("list");
    for id in uses.values.into_iter().rev() {
        let Expr::Binary {
            op, lhs, rhs, span, ..
        } = arena.expr(id)
        else {
            continue;
        };
        let (left, right) = (arena.expr(*lhs), arena.expr(*rhs));
        if !matches!(op, BinaryOp::Mul | BinaryOp::Add)
            || !(is_list(&arena, *lhs) || is_list(&arena, *rhs))
        {
            continue;
        }
        let l = render(text, left, &mut ops)?;
        let r = render(text, right, &mut ops)?;
        let replacement = match op {
            BinaryOp::Mul if is_list(&arena, *rhs) => format!("{name}.Repeat({r}, {l})"),
            BinaryOp::Mul => format!("{name}.Repeat({l}, {r})"),
            _ => format!("{name}.Concat([{l}, {r}])"),
        };
        ops.push((*span, replacement));
    }
    if ops.is_empty() {
        return Ok(text.to_owned());
    }
    if list_name.is_none() {
        import_list(text, &arena, &file, &mut edits);
    }
    edits.extend(ops);
    rewrite::apply(text, edits)
}

fn is_list(arena: &AstArena, id: ExprId) -> bool {
    match arena.expr(id) {
        Expr::List(_) => true,
        Expr::Paren { inner, .. } => is_list(arena, *inner),
        Expr::Binary {
            op: BinaryOp::Add | BinaryOp::Mul,
            lhs,
            rhs,
            ..
        } => is_list(arena, *lhs) || is_list(arena, *rhs),
        _ => false,
    }
}

fn render(text: &str, expr: &Expr, ops: &mut Edits) -> Result<String, CliError> {
    let span = expr.span();
    let nested = ops
        .extract_if(.., |(s, _)| s.start >= span.start && s.end <= span.end)
        .map(|(mut s, value)| {
            s.start -= span.start;
            s.end -= span.start;
            (s, value)
        })
        .collect();
    rewrite::apply(source(text, span), nested)
}

fn import_list(text: &str, arena: &AstArena, file: &File, edits: &mut Edits) {
    if let Some(&last) = arena.import_decls(file.imports).last() {
        let import = arena.import_decl(last);
        if let Some(close) = import.rparen {
            insert(edits, close, close.start, "\n\"list\"\n");
        } else {
            let inner = source(text, import.span)
                .trim_start_matches("import")
                .trim();
            edits.push((import.span, format!("import (\n{inner}\n\"list\"\n)")));
        }
    } else if let Some(package) = file.package {
        insert(
            edits,
            package.span,
            package.span.end,
            "\n\nimport \"list\"\n",
        );
    } else {
        insert(edits, file.span, 0, "import \"list\"\n\n");
    }
}
