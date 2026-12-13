//! Compile path flags once and evaluate their dynamic components in the
//! scope of one input record, or in the explicit --with-context envelope.
use std::path::Path;

use rscue_core::{FileId, MaterializedValue, Severity, ValueView, VecDiagnosticSink, rawarg};
use rscue_evaluator::{CueEvaluator, EvalOptions};
use rscue_parser::{Decl, FieldConstraint, FieldLabelKind, parse_file};

use super::mod_common::plain;
use super::schema::{label, quoted};
use crate::args::ConversionArgs;
use crate::error::CliError;
use crate::target::{materialized_to_cue_expr, materialized_to_cue_file};

enum Component {
    Label(String),
    Expression(String),
}

pub(super) struct Placement {
    components: Vec<Component>,
    with_context: bool,
}

impl Placement {
    pub fn new(args: &ConversionArgs) -> Result<Self, CliError> {
        let mut components = Vec::new();
        for path in &args.paths {
            let path = path.trim();
            if path.is_empty() {
                return Err(plain("empty path component"));
            }
            if !path.ends_with(':') {
                let expr = if path.starts_with("\\(") && path.ends_with(')') {
                    format!("\"{path}\"")
                } else {
                    path.to_owned()
                };
                components.push(Component::Expression(expr));
                continue;
            }
            let mut diags = VecDiagnosticSink::new();
            let src = format!("{path} _");
            let (file, arena) = parse_file(FileId::new(0), &src, &mut diags);
            let invalid = || plain(format!("invalid path {path:?}"));
            if diags
                .diagnostics()
                .iter()
                .any(|d| d.severity == Severity::Error)
                || file.package.is_some()
                || !arena.import_decls(file.imports).is_empty()
            {
                return Err(invalid());
            }
            let [id] = arena.decl_list(file.decls) else {
                return Err(invalid());
            };
            let Decl::Field(field) = arena.decl(*id) else {
                return Err(invalid());
            };
            let field = arena.field(*field);
            for part in arena.field_labels(field.labels) {
                if part.constraint != FieldConstraint::None
                    || part.prefix_alias.is_some()
                    || part.postfix_alias.is_some()
                {
                    return Err(invalid());
                }
                components.push(match part.kind {
                    FieldLabelKind::Ident(n) => Component::Label(arena.str(n.name).to_owned()),
                    FieldLabelKind::String(s) => Component::Label(label(arena.str(s.value))),
                    FieldLabelKind::Dynamic(_) | FieldLabelKind::Interpolation(_) => {
                        Component::Expression(
                            src[part.span.start as usize..part.span.end as usize].to_owned(),
                        )
                    }
                    _ => return Err(invalid()),
                });
            }
        }
        Ok(Self {
            components,
            with_context: args.with_context,
        })
    }

    pub fn labels(
        &self,
        path: &Path,
        index: usize,
        count: usize,
        data: &MaterializedValue,
        schema: Option<&str>,
    ) -> Result<Vec<String>, CliError> {
        let dynamic: Vec<_> = self
            .components
            .iter()
            .filter_map(|p| match p {
                Component::Expression(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        let mut result = Vec::with_capacity(self.components.len());
        let mut values = None;
        if !dynamic.is_empty() {
            let mut source = String::new();
            for name in ["strings", "path", "strconv", "math", "list"] {
                if dynamic
                    .iter()
                    .any(|expr| expr.contains(&format!("{name}.")))
                {
                    source.push_str(&format!("import \"{name}\"\n"));
                }
            }
            if self.with_context {
                let filename = quoted(&rawarg::decode(path.as_os_str()));
                let value = materialized_to_cue_expr(data);
                source.push_str(&format!(
                    "filename: {filename}\nindex: {index}\nrecordCount: {count}\ndata: {value}\n"
                ));
            } else if let Some(cue) = schema {
                source.push_str(cue);
            } else {
                source.push_str(&materialized_to_cue_file(data, None));
            }
            // Imports are file scoped. Bind the expressions in the same
            // file and evaluate all the labels of this record in one pass.
            let key = "_rscue_label_values";
            source.push_str(&format!("\n{key}: [{}]\n", dynamic.join(", ")));
            let out =
                CueEvaluator::new().eval_source(&source, &EvalOptions::default().with_expr(key))?;
            if let Some(error) = out
                .diagnostics
                .iter()
                .find(|e| e.severity == Severity::Error)
            {
                return Err(plain(format!(
                    "error evaluating label {}: {}",
                    dynamic.join(", "),
                    error.message.replace('\'', "\"")
                )));
            }
            values = Some(out.value);
        }
        let mut next = 0;
        for part in &self.components {
            let expr = match part {
                Component::Label(s) => {
                    result.push(s.clone());
                    continue;
                }
                Component::Expression(expr) => expr,
            };
            let value = values
                .as_ref()
                .and_then(|v| v.list_elem(next))
                .ok_or_else(|| plain(format!("error evaluating label {expr}")))?;
            next += 1;
            if let Some(v) = value.as_str() {
                result.push(label(v));
            } else {
                let reason = value
                    .bottom_info()
                    .map(|info| info.message.into_owned())
                    .or_else(|| rscue_export::export_json(value).ok())
                    .unwrap_or_else(|| "expected a concrete string".into());
                return Err(plain(format!(
                    "error evaluating label {expr}: {}",
                    reason.trim()
                )));
            }
        }
        Ok(result)
    }
}

pub(super) fn wrap(labels: &[String], expr: &str) -> String {
    if labels.is_empty() {
        expr.to_owned()
    } else {
        format!("{}: {expr}", labels.join(": "))
    }
}
