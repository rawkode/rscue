mod cue;

use std::path::Path;

use rayon::prelude::*;

use rscue_core::{Diagnostic, Severity, rawarg};
use rscue_evaluator::EvaluatedValue;
use rscue_export::{
    AnyExporter, ExportError, ExportFormat, JsonExporter, JsonOptions, YamlExporter, YamlOptions,
};

use super::mod_common::plain;
use super::sources::{OutputKind, write_output_with};
use crate::args::OutputFormatArg;
use crate::diag::{CollectedValidation, collect_selection_diagnostics, export_error_to_diagnostic};
use crate::error::CliError;
use crate::target::EvalBatch;
use crate::traits::CliContext;

/// An explicit encoding takes precedence over a suffix. An unqualified
/// stdout target uses the command default.
pub(super) fn output_target(
    requested: Option<OutputFormatArg>,
    path: Option<&Path>,
    default: OutputFormatArg,
) -> Result<(OutputFormatArg, Option<&Path>), CliError> {
    if let Some((encoding, name)) = path.and_then(Path::to_str).and_then(|p| p.split_once(':'))
        && encoding.len() > 1
        && !encoding.contains(['/', '\\'])
    {
        let format = OutputFormatArg::parse(encoding).map_err(plain)?;
        return Ok((format, Some(Path::new(name))));
    }
    if let Some(format) = requested {
        return Ok((format, path));
    }
    let Some(name) = path.filter(|p| *p != Path::new("-")) else {
        return Ok((default, path));
    };
    let Some(ext) = name.extension().and_then(|ext| ext.to_str()) else {
        return Err(plain(format!(
            "no encoding specified for file {:?}",
            name.as_os_str()
        )));
    };
    let format = OutputFormatArg::parse(ext)
        .map_err(|_| plain(format!("unknown file extension .{ext}")))?;
    Ok((format, path))
}

pub(super) fn exporter(encoding: OutputFormatArg) -> AnyExporter {
    match encoding {
        OutputFormatArg::JsonCompact => AnyExporter::Json(JsonExporter::new(
            JsonOptions::compact().with_trailing_newline(true),
        )),
        OutputFormatArg::YamlUnindented => AnyExporter::Yaml(YamlExporter::new(
            YamlOptions::new().with_indent_sequences(false),
        )),
        _ => AnyExporter::from_format(encoding.into()),
    }
}

pub(super) fn compact_cue(text: &str) -> Result<String, CliError> {
    rscue_parser::format::compact_source(text)
        .map_err(|diag| plain(format!("cannot compact CUE output: {}", diag[0].message)))
}

pub(super) struct BatchRenderPlan<'a> {
    pub exporter: AnyExporter,
    pub package_header: Option<&'a str>,
    pub expression_headers: bool,
    /// Evaluation reports each independent record. Export stops at the first failing one.
    pub evaluate_all: bool,
    require_concrete: bool,
    compact_cue: bool,
    separator: &'static [u8],
}

impl BatchRenderPlan<'_> {
    pub(super) fn new(encoding: OutputFormatArg, require_concrete: bool) -> Self {
        Self {
            exporter: exporter(encoding),
            compact_cue: encoding == OutputFormatArg::CueCompact,
            package_header: None,
            expression_headers: false,
            evaluate_all: false,
            require_concrete,
            separator: match ExportFormat::from(encoding) {
                ExportFormat::Cue => b"// ---\n",
                ExportFormat::Yaml => b"---\n",
                _ => b"",
            },
        }
    }
}

/// Per-item work done independently (and in parallel) for every batch item.
struct RenderedItem {
    collected: CollectedValidation,
    exported: Result<Vec<u8>, ExportError>,
}

pub(super) fn render_batch(
    ctx: &mut CliContext<'_>,
    batch: &mut EvalBatch,
    plan: &BatchRenderPlan<'_>,
    all_errors: bool,
    outfile: Option<&Path>,
    force: bool,
) -> Result<(), CliError> {
    let mut errors: Vec<Diagnostic> = batch
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .cloned()
        .collect();

    // Validate and export every item up front (in parallel for multi-package batches such
    // as `./...`); results are then consumed in item order, exactly as a sequential pass.
    let rendered = if errors.is_empty() || all_errors {
        render_items(&batch.items, plan)
    } else {
        Vec::new()
    };

    // Keep successful independent values for stdout. Files are still staged
    // atomically and are never opened if any input was invalid.
    let bad_inputs = !errors.is_empty();
    let mut buffers = Vec::with_capacity(rendered.len());
    for (index, mut item) in rendered.into_iter().enumerate() {
        batch.locate_row(index, &mut item.collected);
        let issues = item
            .collected
            .into_errors(plan.require_concrete, all_errors);
        if !issues.is_empty() {
            errors.extend(issues);
            if plan.evaluate_all || all_errors {
                continue;
            }
            break;
        }
        let bytes = match item.exported {
            Ok(bytes) if plan.compact_cue => {
                let text = std::str::from_utf8(&bytes).map_err(plain)?;
                compact_cue(text)?.into_bytes()
            }
            Ok(bytes) => bytes,
            Err(err) => {
                errors.push(export_error_to_diagnostic(&err));
                if plan.evaluate_all || all_errors {
                    continue;
                }
                break;
            }
        };
        buffers.push((index, bytes));
    }
    if !errors.is_empty() {
        batch.locate_errors(&mut errors);
        ctx.emit_diagnostics(&errors, &batch.source_map)?;
        if bad_inputs || buffers.is_empty() || outfile.is_some_and(|p| p != Path::new("-")) {
            return Err(CliError::Reported {
                count: errors.len(),
            });
        }
    }
    write_output_with(ctx, outfile, force, OutputKind::Explicit, |sink| {
        if let Some(package) = plan.package_header {
            sink.write_str("package ")?;
            sink.write_bytes(&rawarg::to_bytes(package))?;
            sink.write_str("\n\n")?;
        }
        for (index, (source, bytes)) in buffers.into_iter().enumerate() {
            let label = &batch.items[source].0;
            if plan.expression_headers {
                sink.write_str("// ")?;
                sink.write_str(label)?;
                sink.write_str("\n")?;
            } else if index > 0 {
                sink.write_bytes(plan.separator)?;
            }
            sink.write_bytes(&bytes)?;
        }
        Ok(())
    })?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(CliError::Reported {
            count: errors.len(),
        })
    }
}

fn render_item(
    value: &EvaluatedValue,
    plan: &BatchRenderPlan<'_>,
) -> RenderedItem {
    let collected = if matches!(&plan.exporter, AnyExporter::Cue(cue) if cue.inline_errors()) {
        // Parsing, loading and compilation errors remain in batch.diagnostics.
        CollectedValidation::default()
    } else {
        collect_selection_diagnostics(value)
    };
    let exported = match &plan.exporter {
        AnyExporter::Cue(cue) => {
            let mut document = cue::Document::default();
            let prefix = value
                .selection()
                .filter(|_| cue.inline_errors())
                .map_or("", |(path, _)| path);
            let conflict = value.shared_path().unwrap_or(prefix);
            cue.export_at_paths(value, &mut document, prefix, conflict)
                .map(|()| document.finish())
        }
        exporter => {
            let mut bytes = Vec::new();
            exporter.export_to(value, &mut bytes).map(|()| bytes)
        }
    };
    RenderedItem {
        collected,
        exported,
    }
}

fn render_items(
    items: &[(String, EvaluatedValue)],
    plan: &BatchRenderPlan<'_>,
) -> Vec<RenderedItem> {
    if items.len() < 4 {
        return items
            .iter()
            .map(|(_, value)| render_item(value, plan))
            .collect();
    }

    items
        .par_iter()
        .map(|(_, value)| render_item(value, plan))
        .collect()
}
