//! Compile path flags once and evaluate their dynamic components in the
//! scope of one input record, or in the explicit --with-context envelope.
use std::path::Path;

use rscue_core::{
    FieldInfo, FileId, MaterializedValue, Severity, ValueView, VecDiagnosticSink, rawarg,
};
use rscue_evaluator::{CueEvaluator, EvalOptions, EvaluatedValue};
use rscue_parser::{Decl, FieldConstraint, FieldLabelKind, parse_file};

use super::mod_common::plain;
use super::schema::{label, quoted};
use crate::args::PlacementArgs;
use crate::error::CliError;
use crate::target::{DataDocument, materialized_to_cue_expr, materialized_to_cue_file};

pub(crate) type Record = (Vec<String>, MaterializedValue);

enum Component {
    Label(String),
    Expression(String),
}

pub(crate) struct Placement {
    list: bool,
    components: Vec<Component>,
    with_context: bool,
}

impl Placement {
    pub fn for_evaluation(
        args: &PlacementArgs,
        has_schema: bool,
    ) -> Result<Option<Self>, CliError> {
        if !args.list && args.paths.is_empty() {
            if args.with_context {
                return Err(plain(
                    r#"flag "with-context" must be used with at least one of flag "path", "list", or "files""#,
                ));
            }
            return Ok(None);
        }
        if has_schema {
            return Err(plain(
                r#"cannot combine --schema flag with flag "path", "list", or "files""#,
            ));
        }
        Self::new(args).map(Some)
    }

    pub fn new(args: &PlacementArgs) -> Result<Self, CliError> {
        let mut components = Vec::new();
        for path in &args.paths {
            let path = path.trim();
            if path.is_empty() {
                return Err(plain("empty path component"));
            }
            if !path.ends_with(':') {
                if path.contains(':') {
                    // A colon in a string, slice or struct is legal. A field
                    // declaration here usually means an unterminated path.
                    let mut diags = VecDiagnosticSink::new();
                    let (file, arena) = parse_file(FileId::new(0), path, &mut diags);
                    if let [id] = arena.decl_list(file.decls)
                        && matches!(arena.decl(*id), Decl::Field(_))
                    {
                        return Err(plain(format!(
                            "invalid path {path:?}: full paths must end with a colon"
                        )));
                    }
                }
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
            list: args.list,
            with_context: args.with_context,
        })
    }

    pub fn records(
        &self,
        dir: &Path,
        docs: Vec<DataDocument>,
        mut placements: Option<&mut Vec<(usize, String)>>,
    ) -> Result<Vec<Record>, CliError> {
        let count = docs.len();
        let mut records = Vec::with_capacity(count);
        let mut indices = std::collections::HashMap::new();
        for doc in docs {
            let Some(record) = self.record(&dir.join(doc.path), doc.doc_index, count, doc.value)?
            else {
                continue;
            };
            if let Some(placements) = placements.as_deref_mut() {
                // Rendering groups lists by label. Each group has its own
                // index, and a skipped document consumes no list position.
                let mut path = String::new();
                for label in &record.0 {
                    if label.starts_with('"')
                        && let Ok(name) = serde_json::from_str::<String>(label)
                    {
                        rscue_core::diag::push_field(&mut path, &name);
                    } else {
                        rscue_core::diag::push_relative_path(&mut path, label);
                    }
                }
                if self.list {
                    let index = indices.entry(path.clone()).or_insert(0usize);
                    rscue_core::diag::push_relative_path(&mut path, &index.to_string());
                    *index += 1;
                }
                placements.push((doc.doc_index, path));
            }
            records.push(record);
        }
        Ok(records)
    }

    pub fn record(
        &self,
        path: &Path,
        index: usize,
        count: usize,
        value: MaterializedValue,
    ) -> Result<Option<Record>, CliError> {
        match self.labels(path, index, count, &value, None) {
            Ok(labels) => Ok(Some((labels, value))),
            // A null document has no fields to use in a computed path.
            // Resolve the path first so fixed and context-only paths keep
            // nulls and subsequent records retain their original indexes.
            Err(_) if matches!(value, MaterializedValue::Null) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn render(&self, records: &[Record], package: Option<&str>) -> Result<String, CliError> {
        super::import::render(records, self.list, package, false, None)
    }

    /// CUE inputs are placed after expression selection. Keep the original
    /// value tree so that optional fields, definitions and spans survive.
    pub fn wrap_cue(&self, mut value: EvaluatedValue) -> Result<EvaluatedValue, CliError> {
        use rscue_export::{CueExporter, Exporter};
        let mut scope = String::new();
        if self
            .components
            .iter()
            .any(|part| matches!(part, Component::Expression(_)))
        {
            scope = CueExporter::all().export_to_string(&value)?;
        }
        let labels = self.evaluate_labels(
            Path::new(""),
            0,
            1,
            &MaterializedValue::Null,
            Some(&scope),
            false,
        )?;
        for key in labels.into_iter().rev() {
            let info = if key.starts_with('_') {
                return Err(plain(format!(
                    "invalid path: hidden label {key} not allowed"
                )));
            } else if key.starts_with('#') {
                FieldInfo::definition(key)
            } else if key.starts_with('"') {
                FieldInfo::regular(serde_json::from_str::<String>(&key).map_err(plain)?)
            } else {
                FieldInfo::regular(key)
            };
            value = value.under_field(info);
        }
        Ok(value)
    }

    pub fn labels(
        &self,
        path: &Path,
        index: usize,
        count: usize,
        data: &MaterializedValue,
        schema: Option<&str>,
    ) -> Result<Vec<String>, CliError> {
        self.evaluate_labels(path, index, count, data, schema, self.with_context)
    }

    fn evaluate_labels(
        &self,
        path: &Path,
        index: usize,
        count: usize,
        data: &MaterializedValue,
        schema: Option<&str>,
        with_context: bool,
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
            if with_context {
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
