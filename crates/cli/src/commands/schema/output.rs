//! Keep the declaration graph until schema generation so references,
//! comments and selectors survive evaluation, even with mixed data inputs.
use std::path::Path;

use rscue_core::{FileId, Severity, SourceFile, SourceMap};
use rscue_export::schema::{SchemaFormat, SchemaSource, generate_for_value};
use rscue_export::{CueExporter, ExportFormat, Exporter, YamlOptions};
use serde::Serialize;

use super::super::{
    def,
    render::{OutputMode, compact_cue},
    sources::write_output,
};
use super::{CliError, data_body, format, plain};
use crate::args::{PlacementArgs, SchemaDialect, SchemaOutput};
use crate::diag::collect_value_diagnostics;
use crate::target::{EvalRequest, execute_definition_request};
use crate::traits::CliContext;

pub(in crate::commands) fn write(
    ctx: &mut CliContext<'_>,
    request: EvalRequest<'_>,
    placement: &PlacementArgs,
    output: SchemaOutput,
    outfile: Option<&Path>,
    force: bool,
    mode: OutputMode,
) -> Result<i32, CliError> {
    let mut options = request.eval_options.clone();
    options.concrete = false;
    options.all_definitions = true;
    options.export_data_only = false;
    let request = EvalRequest {
        eval_options: &options,
        ..request
    };
    let (mut batch, inputs) = execute_definition_request(ctx, &request, Some(placement))?;
    let mut errors: Vec<_> = batch
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .cloned()
        .collect();
    for (_, value) in &batch.items {
        errors.extend(collect_value_diagnostics(value, true).hard_errors);
    }
    if !errors.is_empty() {
        batch.locate_errors(&mut errors);
        ctx.emit_diagnostics(&errors, &batch.source_map)?;
        return Err(CliError::Reported {
            count: errors.len(),
        });
    }

    let mut bytes = Vec::new();
    let width = request.expressions.len().max(1);
    for (index, (_, value)) in batch.items.iter().enumerate() {
        let standalone;
        let (sources, selector) = if let Some(inputs) = &inputs {
            let root = *inputs
                .graph
                .roots
                .get(index / width)
                .ok_or_else(|| plain("missing package for schema output"))?;
            let sources = inputs.graph.packages[root]
                .files
                .iter()
                .map(|file| {
                    let text = batch
                        .source_map
                        .get_file(file.file_id)
                        .expect("loaded file ID")
                        .source();
                    SchemaSource::file(file.file_id, text)
                })
                .collect::<Vec<_>>();
            (
                sources,
                request.expressions.get(index % width).map(String::as_str),
            )
        } else {
            // Independent input records have already been selected and do
            // not share a package. Never use a previous record's graph.
            standalone = CueExporter::all().export_to_string(value)?;
            (vec![SchemaSource::file(FileId::new(0), &standalone)], None)
        };
        let dialect = match output.dialect {
            SchemaDialect::OpenApi => SchemaFormat::OpenApi {
                version: "3.0.0",
                info: None,
                expand_references: matches!(mode, OutputMode::Eval)
                    && output.encoding == ExportFormat::Cue,
                selector,
                all_schemas: output.all_schemas,
            },
            SchemaDialect::JsonSchema => SchemaFormat::JsonSchema { selector },
        };
        let result = generate_for_value(sources, dialect, value).map_err(plain)?;
        let text = encode(&result, output, mode)?;
        def::append(&mut bytes, output.encoding.as_str(), &text);
    }
    write_output(ctx, outfile, force, &bytes)?;
    Ok(0)
}

fn encode(
    result: &serde_json::Value,
    output: SchemaOutput,
    mode: OutputMode,
) -> Result<String, CliError> {
    match output.encoding {
        ExportFormat::Cue => {
            let text = format(&data_body(result))?;
            if output.compact {
                return compact_cue(&text);
            }
            if matches!(mode, OutputMode::Eval) {
                return Ok(text
                    .lines()
                    .map(|line| {
                        let plain = line.trim_start_matches('\t');
                        format!("{}{plain}\n", "    ".repeat(line.len() - plain.len()))
                    })
                    .collect());
            }
            Ok(text)
        }
        ExportFormat::Json if output.compact => Ok(format!("{result}\n")),
        ExportFormat::Json => {
            let mut bytes = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
            result
                .serialize(&mut serde_json::Serializer::with_formatter(
                    &mut bytes, formatter,
                ))
                .map_err(plain)?;
            bytes.push(b'\n');
            String::from_utf8(bytes).map_err(plain)
        }
        ExportFormat::Yaml | ExportFormat::Toml => {
            let data = rscue_stdlib::json_fmt::unmarshal_json(result.to_string().as_bytes())
                .map_err(plain)?;
            if output.encoding == ExportFormat::Toml {
                return Ok(rscue_export::export_toml(&data)?);
            }
            Ok(rscue_export::export_yaml_with(
                &data,
                YamlOptions::new().with_indent_sequences(output.indent_sequences),
            )?)
        }
        ext => Err(plain(format!("unsupported schema encoding {ext}"))),
    }
}
