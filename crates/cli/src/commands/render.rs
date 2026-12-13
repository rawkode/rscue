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
use crate::diag::{CollectedValidation, collect_value_diagnostics, export_error_to_diagnostic};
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
        render_items(&batch.items, plan, all_errors)
    } else {
        Vec::new()
    };

    for item in &rendered {
        errors.extend(item.collected.hard_errors.iter().cloned());
        if plan.require_concrete {
            errors.extend(item.collected.incomplete_errors.iter().cloned());
        }
        if !all_errors && !errors.is_empty() {
            break;
        }
    }

    if !errors.is_empty() {
        if !all_errors {
            errors.truncate(1);
        }
        batch.locate_errors(&mut errors);
        ctx.emit_diagnostics(&errors, &batch.source_map)?;
        return Err(CliError::Reported {
            count: errors.len(),
        });
    }

    // Complete fallible rendering before touching stdout or truncating an output file.
    let mut buffers = Vec::with_capacity(rendered.len());
    for item in rendered {
        match item.exported {
            Ok(bytes) if plan.compact_cue => {
                let text = std::str::from_utf8(&bytes).map_err(plain)?;
                buffers.push(compact_cue(text)?.into_bytes());
            }
            Ok(bytes) => buffers.push(bytes),
            Err(err) => {
                let diag = export_error_to_diagnostic(&err);
                ctx.emit_diagnostics(&[diag], &batch.source_map)?;
                return Err(CliError::Reported { count: 1 });
            }
        }
    }
    write_output_with(ctx, outfile, force, OutputKind::Explicit, |sink| {
        if let Some(package) = plan.package_header {
            sink.write_str("package ")?;
            sink.write_bytes(&rawarg::to_bytes(package))?;
            sink.write_str("\n\n")?;
        }
        for (index, ((label, _), bytes)) in batch.items.iter().zip(buffers).enumerate() {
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
    })
}

fn render_item(
    value: &EvaluatedValue,
    plan: &BatchRenderPlan<'_>,
    all_errors: bool,
) -> RenderedItem {
    let collected = if matches!(&plan.exporter, AnyExporter::Cue(cue) if cue.inline_errors()) {
        // Parsing, loading and compilation errors remain in batch.diagnostics.
        CollectedValidation::default()
    } else {
        collect_value_diagnostics(value, all_errors)
    };
    let mut bytes = Vec::new();
    let exported = plan.exporter.export_to(value, &mut bytes).map(|()| bytes);
    RenderedItem {
        collected,
        exported,
    }
}

fn render_items(
    items: &[(String, EvaluatedValue)],
    plan: &BatchRenderPlan<'_>,
    all_errors: bool,
) -> Vec<RenderedItem> {
    if items.len() < 4 {
        return items
            .iter()
            .map(|(_, value)| render_item(value, plan, all_errors))
            .collect();
    }

    items
        .par_iter()
        .map(|(_, value)| render_item(value, plan, all_errors))
        .collect()
}
