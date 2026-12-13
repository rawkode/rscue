//! Remove redundant declarations by trying edits on an in-memory source map.
//! The loader graph never changes: imports, definitions, build conditions and
//! attributes are not candidates. Each accepted edit preserves every root.
use std::collections::{HashMap, HashSet};

use rscue_core::{FileId, Span, Spanned, VecDiagnosticSink};
use rscue_evaluator::{CueEvaluator, EvalOptions, EvalOutput};
use rscue_export::{CueExporter, CueOptions, Exporter};
use rscue_parser::{
    AstArena, BinaryOp, Decl, DeclId, Expr, ExprId, FieldConstraint, FieldLabelKind,
    format::{Options, format_source},
};

use super::mod_common::plain;
use super::rewrite::{self, Changes, Source};
use super::sources::{Sources, write_output};
use crate::args::TrimArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct TrimCommand(pub TrimArgs);

impl CliCommand for TrimCommand {
    fn name(&self) -> &'static str {
        "trim"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        let (targets, input_forms) =
            crate::target::checked_inputs(&ctx.work_dir, &args.inputs, &rscue_core::OsFileSystem)?;
        let options = EvalOptions {
            input_forms,
            all_definitions: true,
            check_unused: true,
            fallback_language_version: args.language_version.clone(),
            ..Default::default()
        };
        if !targets.data_files.is_empty() {
            return Err(plain("trim requires CUE source files"));
        }
        let mut files = Sources::load(ctx, &targets.cue_targets, options)?;
        let baseline = snapshot(&files.evaluate(ctx, &[])?)?;
        let mut edits = Changes::default();
        let mut visited = HashSet::new();
        let mut ordered = Vec::new();
        let stdin = ctx.work_dir.join("-");
        let stdout = args.outfile.is_some() || args.inputs.iter().any(|p| p == "-");
        for &root in &files.graph.roots {
            for file in &files.graph.packages[root].files {
                ordered.push((file.file_id, file.path.clone()));
            }
        }
        let mut counts = HashMap::new();
        for (id, _) in &ordered {
            if !visited.insert(*id) {
                continue;
            }
            let (_, arena) =
                rscue_parser::parse_file(*id, files.text(*id), &mut VecDiagnosticSink::new());
            for i in 0..arena.field_count() {
                let field = arena.field(rscue_parser::FieldId::from_raw(i as u32));
                for label in arena.field_labels(field.labels) {
                    if let FieldLabelKind::Ident(n) = label.kind {
                        *counts.entry(arena.str(n.name).to_owned()).or_insert(0usize) += 1;
                    }
                }
            }
        }
        visited.clear();
        for (id, path) in &ordered {
            if !visited.insert(*id) {
                continue;
            }
            let before = files.text(*id).to_owned();
            let mut accepted = vec![];
            loop {
                let text = files.text(*id).to_owned();
                let (file, arena) =
                    rscue_parser::parse_file(*id, &text, &mut VecDiagnosticSink::new());
                let mut candidates = Candidates {
                    text: &text,
                    arena: &arena,
                    counts: &counts,
                    edits: vec![],
                };
                candidates.fields(arena.decl_list(file.decls), false);
                // Process inner and later declarations first so remaining byte
                // offsets stay valid. Revisit enclosing structs on the next pass.
                candidates
                    .edits
                    .sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
                let previous = accepted.len();
                while !candidates.edits.is_empty() && previous == accepted.len() {
                    let mut limit = u32::MAX;
                    let layer: Vec<_> = candidates
                        .edits
                        .extract_if(.., |(span, _)| {
                            if span.end > limit {
                                return false;
                            }
                            limit = span.start;
                            true
                        })
                        .collect();
                    try_group(&mut files, &baseline, *id, &layer, &mut accepted)?;
                }
                if previous == accepted.len() {
                    break;
                }
            }
            if !accepted.is_empty() || args.simplify || stdout {
                let formatted = format_source(
                    files.text(*id),
                    Options {
                        simplify: args.simplify,
                        ..Default::default()
                    },
                )
                .map_err(|d| plain(&d[0].message))?;
                files.map.replace_source(*id, formatted);
            }
            if args.trace {
                for span in accepted {
                    let (line, col) =
                        rscue_loader::syntax::line_column(&before, span.start as usize);
                    ctx.stderr.write_str(&format!(
                        "{}:{line}:{col}: redundant\n",
                        rewrite::display_path(path, &ctx.work_dir)
                    ))?;
                }
            }
            if !stdout && !args.dry_run && path != &stdin && files.text(*id) != before {
                let source = Source::read(path)?;
                if source.text() != before {
                    return Err(plain(format!("{} changed during trim", path.display())));
                }
                edits.add(source, files.text(*id).to_owned());
            }
        }
        if !equivalent(&files, &baseline) {
            return Err(plain("trim changed the evaluated output; no files written"));
        }
        if !args.dry_run {
            if stdout {
                let mut bytes = vec![];
                for (id, _) in ordered {
                    bytes.extend_from_slice(files.text(id).as_bytes());
                }
                write_output(ctx, args.outfile.as_deref(), args.force, &bytes)?;
            } else {
                edits.write()?;
            }
        }
        Ok(0)
    }
}

// A group of independent edits needs only one evaluation on the common
// success path. Bisect an unsuccessful group, trying the higher offsets
// first. The right half still uses the original offsets after the left
// half succeeds because the source ranges are in descending order.
fn try_group(
    files: &mut Sources,
    baseline: &[String],
    id: FileId,
    edits: &[(Span, String)],
    accepted: &mut Vec<Span>,
) -> Result<(), CliError> {
    let old = files.text(id).to_owned();
    let trial = rewrite::apply(&old, edits.to_vec())?;
    if trial.len() < old.len() {
        files.map.replace_source(id, trial);
        if equivalent(files, baseline) {
            accepted.extend(edits.iter().map(|(span, _)| *span));
            return Ok(());
        }
        files.map.replace_source(id, old);
    }
    if edits.len() > 1 {
        let (later, earlier) = edits.split_at(edits.len() / 2);
        try_group(files, baseline, id, later, accepted)?;
        try_group(files, baseline, id, earlier, accepted)?;
    }
    Ok(())
}

fn snapshot(out: &EvalOutput) -> Result<Vec<String>, CliError> {
    let writer = CueExporter::new(
        CueOptions::all()
            .with_attributes(true)
            .with_resolve_defaults(true),
    );
    out.roots
        .iter()
        .map(|(_, value)| writer.export_to_string(value).map_err(CliError::from))
        .collect()
}

fn equivalent(files: &Sources, baseline: &[String]) -> bool {
    let Ok(out) = CueEvaluator::new().eval_loaded(&files.graph, files.map.clone(), &files.options)
    else {
        return false;
    };
    !out.has_errors() && snapshot(&out).is_ok_and(|now| now == baseline)
}

struct Candidates<'a> {
    text: &'a str,
    arena: &'a AstArena,
    counts: &'a HashMap<String, usize>,
    edits: Vec<(Span, String)>,
}

impl Candidates<'_> {
    fn fields(&mut self, decls: &[DeclId], constrained: bool) {
        let has_embedding = decls
            .iter()
            .any(|&d| matches!(self.arena.decl(d), Decl::Embedding(_)));
        for &id in decls {
            let Decl::Field(field) = self.arena.decl(id) else {
                continue;
            };
            let field = self.arena.field(*field);
            let labels = self.arena.field_labels(field.labels);
            if !field.attrs.is_empty()
                || labels.iter().any(|label| {
                    label.constraint != FieldConstraint::None
                        || label.prefix_alias.is_some()
                        || label.postfix_alias.is_some()
                        || match label.kind {
                            FieldLabelKind::Ident(n) => {
                                self.arena.str(n.name).starts_with(['#', '_'])
                            }
                            FieldLabelKind::String(_) => false,
                            _ => true,
                        }
                })
            {
                continue;
            }
            let repeated = labels.iter().any(|label| match label.kind {
                FieldLabelKind::Ident(n) => self
                    .counts
                    .get(self.arena.str(n.name))
                    .is_some_and(|n| *n > 1),
                FieldLabelKind::String(_) => true,
                _ => false,
            });
            let possible = constrained || repeated || has_embedding;
            let expr = self.arena.expr(field.value);
            let suffix = &self.text[field.span.end as usize..];
            let commented = suffix
                .trim_start_matches([' ', '\t', ','])
                .starts_with("//");
            // A single occurrence introduces the final label even if a
            // surrounding pattern specifies all of its children.
            let introduces_label = labels.last().is_some_and(|l| {
                matches!(l.kind,
                FieldLabelKind::Ident(n) if self.counts.get(self.arena.str(n.name)) == Some(&1))
            });
            if possible
                && (!introduces_label || has_embedding || constrained)
                && !commented
                && self.dispensable(field.value)
            {
                self.edits.push((self.removal(field.span), String::new()));
            }
            self.value(field.value, possible);
            if possible && matches!(expr, Expr::Struct(s) if s.decls.is_empty() && !s.closed_hash) {
                self.edits.push((expr.span(), "_".to_owned()));
            }
        }
    }

    fn value(&mut self, id: ExprId, constrained: bool) {
        match self.arena.expr(id) {
            Expr::Struct(st) if !st.closed_hash => {
                self.fields(self.arena.decl_list(st.decls), constrained)
            }
            Expr::List(list) if list.ellipsis.is_none() => {
                for &item in self.arena.expr_list(list.elems) {
                    self.value(item, constrained);
                    if constrained
                        && matches!(self.arena.expr(item), Expr::Struct(st) if st.decls.is_empty())
                    {
                        self.edits
                            .push((self.arena.expr(item).span(), "_".to_owned()));
                    }
                }
            }
            Expr::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
                span,
                ..
            } => {
                self.value(*lhs, true);
                self.value(*rhs, true);
                if matches!(self.arena.expr(*rhs),Expr::Struct(st) if st.decls.is_empty()) {
                    self.edits.push((
                        Span::new(span.file, self.arena.expr(*lhs).span().end, span.end),
                        String::new(),
                    ));
                }
            }
            Expr::Paren { inner, .. } => self.value(*inner, constrained),
            _ => {}
        }
    }

    // Never delete the schema that supplies a value, a reference to a live
    // expression, a comprehension, an explicit closure, or a field attribute.
    fn dispensable(&self, id: ExprId) -> bool {
        match self.arena.expr(id) {
            Expr::Int(_) | Expr::Float(_) | Expr::Bool{..} | Expr::Null(_) | Expr::String(_) | Expr::Bytes(_) => true,
            Expr::Ident(n) => matches!(self.arena.str(n.name),"int"|"float"|"number"|"string"|"bytes"|"bool"|"_"),
            Expr::Struct(st) if !st.closed_hash => self.arena.decl_list(st.decls).iter().all(|&d| {
                let Decl::Field(fid) = self.arena.decl(d) else { return false; };
                let f = self.arena.field(*fid);
                f.attrs.is_empty() && self.arena.field_labels(f.labels).iter().all(|l|
                    matches!(l.kind,FieldLabelKind::Ident(n) if !self.arena.str(n.name).starts_with(['#','_']))
                    && l.prefix_alias.is_none() && l.postfix_alias.is_none() && l.constraint == FieldConstraint::None)
                    && self.dispensable(f.value)
            }),
            Expr::List(list) if list.ellipsis.is_none() => self.arena.expr_list(list.elems).iter().all(|&e|self.dispensable(e)),
            _ => false,
        }
    }

    fn removal(&self, mut span: Span) -> Span {
        let before = &self.text[..span.start as usize];
        let after = &self.text[span.end as usize..];
        let next = after.trim_start_matches([' ', '\t']);
        if let Some(rest) = next.strip_prefix(',') {
            span.end += (after.len() - rest.trim_start_matches([' ', '\t']).len()) as u32;
        } else if before.trim_end_matches([' ', '\t']).ends_with(',') {
            span.start = (before.trim_end_matches([' ', '\t']).len() - 1) as u32;
        } else if before.rsplit('\n').next().unwrap_or("").trim().is_empty()
            && next.starts_with('\n')
        {
            let mut start = before.rfind('\n').map_or(0, |i| i + 1);
            while start > 0 {
                let prev = self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
                if !self.text[prev..start].trim_start().starts_with("//") {
                    break;
                }
                start = prev;
            }
            if self.text[..start].ends_with("\n\n") {
                start -= 1;
            }
            span.start = start as u32;
            span.end += (after.len() - next.len() + 1) as u32;
        }
        span
    }
}
