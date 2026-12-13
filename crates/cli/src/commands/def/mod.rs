//! Consolidate a CUE package without discarding its schema expressions.
mod document;
mod embeds;

use std::path::Path;

use rscue_core::{OsFileSystem, Severity, SourceMap, ValueView};
use rscue_evaluator::{EvalOptions, TagBinding};
use rscue_export::{CueExporter, CueOptions, ExportFormat, Exporter};
use rscue_parser::format::{Options, format_source};

use super::mod_common::plain;
use super::schema;
use super::sources::{Sources, write_output};
use crate::args::{DefArgs, ExportArgs, OutputFormatArg};
use super::render::{OutputMode,output_target};
use super::export::ExportCommand;
use crate::diag::collect_value_diagnostics;
use crate::error::CliError;
use crate::target::{
    EvalRequest, checked_inputs, execute_definition_request, execute_eval_request,
};
use crate::traits::{CliCommand, CliContext};

pub struct DefCommand(pub DefArgs);

impl CliCommand for DefCommand {
    fn name(&self) -> &'static str {
        "def"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        let data = &args.data;
        let (mut encoding, mut outfile) = (args.out.as_deref(), data.outfile.as_deref());
        if let Some(raw) = outfile.and_then(Path::to_str)
            && let Some((prefix, path)) = raw.split_once(':')
            && prefix.len() > 1
        {
            encoding = Some(prefix);
            outfile = Some(Path::new(path));
        }
        let format = encoding
            .or_else(|| outfile.and_then(Path::extension).and_then(|e| e.to_str()))
            .unwrap_or("cue");
        let encoding = if format.starts_with("jsonschema") || format.starts_with("openapi") {
            None
        } else {
            let target = output_target(
                Some(OutputFormatArg::parse(format).map_err(plain)?),
                outfile,
                OutputMode::Def,
            )?;
            if target.graph {
                // Graph output resolves references and omits definitions.
                // Share the concrete pipeline, including selection and placement.
                return ExportCommand::new(
                    ExportArgs {
                        out: Some(target.encoding),
                        outfile: target.path.map(Path::to_owned),
                        inputs: args.inputs.clone(),
                        placement: data.placement.clone(),
                        schemas: data.schemas.clone(),
                        expressions: args.expressions.clone(),
                        inject: args.inject.clone(),
                        inject_vars: args.inject_vars,
                        package: data.package.clone(),
                        force: data.force,
                        language_version: data.language_version.clone(),
                        ..Default::default()
                    },
                    false,
                )
                .execute(ctx);
            }
            Some(target.encoding)
        };
        let format = encoding
            .map(|e| ExportFormat::from(e).as_str())
            .unwrap_or(format);
        let prepare = |text: String| {
            if encoding == Some(OutputFormatArg::CueCompact) {
                super::render::compact_cue(&text)
            } else {
                Ok(text)
            }
        };
        if format == "cue"
            && let Some(text) = super::proto::definition(&ctx.work_dir, &args.inputs, data)?
        {
            write_output(ctx, outfile, data.force, prepare(text)?.as_bytes())?;
            return Ok(0);
        }
        let (classified, input_forms) = checked_inputs(&ctx.work_dir, &args.inputs, &OsFileSystem)?;
        let opts = EvalOptions {
            input_forms,
            tags: args.inject.iter().map(|s| TagBinding::parse(s)).collect(),
            inject_vars: args.inject_vars,
            check_unused: true,
            fallback_language_version: data.language_version.clone(),
            all_definitions: true,
            ..Default::default()
        };
        if format == "cue"
            && let Some(result) = schema::decode(&ctx.work_dir, &args.inputs, data)?
        {
            write_output(ctx, outfile, data.force, prepare(result)?.as_bytes())?;
            return Ok(0);
        }
        let mut output = Vec::new();
        let place_data = !classified.data_files.is_empty()
            && (data.placement.list || !data.placement.paths.is_empty() || args.inline_imports);
        if classified.data_files.is_empty() || place_data {
            if !data.schemas.is_empty() {
                return Err(plain("-d/--schema flag requires non-CUE input files"));
            }
            let mut sources = if classified.cue_targets.is_empty() {
                Sources {
                    graph: crate::target::make_empty_loaded_result(None),
                    map: Default::default(),
                    options: opts,
                }
            } else {
                Sources::load(ctx, &classified.cue_targets, opts)?
            };
            if place_data {
                let records = placed(ctx, data, &classified.data_files)?;
                let &[root] = sources.graph.roots.as_slice() else {
                    return Err(plain("cannot combine data files with multiple packages"));
                };
                let file_id = sources.map.add_file("<placed data>", records);
                sources.graph.packages[root]
                    .files
                    .push(rscue_loader::LoadedFile {
                        file_id,
                        path: ctx.work_dir.join("~placed.cue"),
                        header: Default::default(),
                    });
            }
            let checked = if format == "cue" {
                let mut values = Default::default();
                let out = sources.evaluate_with_embeds(ctx, &args.expressions, &mut values)?;
                embeds::inline(&mut sources, values)?;
                out
            } else {
                sources.evaluate(ctx, &args.expressions)?
            };
            if place_data {
                for &root in &sources.graph.roots {
                    sources.graph.packages[root].package_name = None;
                }
            }
            let width = args.expressions.len().max(1);
            for (i, (_, value)) in checked.roots.iter().enumerate() {
                let root = sources.graph.roots[i / width];
                let selector = args.expressions.get(i % width).map(String::as_str);
                let text = if format == "cue" {
                    document::consolidate(&sources, root, selector, value, args)?
                } else if format.starts_with("jsonschema") || format.starts_with("openapi") {
                    schema::encode(&sources, root, selector, format)?
                } else {
                    encode(encoding, value)?
                };
                append(&mut output, format, &prepare(text)?);
            }
        } else {
            let request = EvalRequest {
                inputs: &args.inputs,
                eval_options: &opts,
                expressions: &args.expressions,
                schemas: &data.schemas,
                independent_data_docs: data.placement.merge == Some(false) || data.placement.list,
                require_schema_for_data: false,
            };
            let (mut batch, retained) = if format == "cue" && !classified.cue_targets.is_empty() {
                execute_definition_request(ctx, &request)?
            } else {
                (execute_eval_request(ctx, &request)?, None)
            };
            let mut errors: Vec<_> = batch
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .cloned()
                .collect();
            for (_, value) in &batch.items {
                errors.extend(collect_value_diagnostics(value, true).into_errors(false, false));
                if !errors.is_empty() {
                    break;
                }
            }
            if !errors.is_empty() {
                batch.locate_errors(&mut errors);
                ctx.emit_diagnostics(&errors, &batch.source_map)?;
                return Err(CliError::Reported {
                    count: errors.len(),
                });
            }
            let sources = retained.map(|inputs| {
                let root = inputs.graph.roots[0];
                let sources = Sources {
                    graph: inputs.graph,
                    map: batch.source_map,
                    options: opts,
                };
                (sources, root, inputs.data_count)
            });
            for (index, (_, val)) in batch.items.into_iter().enumerate() {
                if let Some((sources, root, data_count)) = &sources
                    && let Some(text) = document::with_data(
                        sources,
                        *root,
                        *data_count,
                        args.expressions.get(index).map(String::as_str),
                        &val,
                        args,
                    )?
                {
                    append(&mut output, format, &prepare(text)?);
                    continue;
                }
                let mut text = encode(encoding, &val)?;
                if format == "cue" {
                    if let Some(pkg) = &data.package {
                        text = format!("package {pkg}\n\n{text}");
                    }
                    text = formatted(&text)?;
                }
                append(&mut output, format, &prepare(text)?);
            }
        }
        write_output(ctx, outfile, data.force, &output)?;
        Ok(0)
    }
}

fn append(output: &mut Vec<u8>, format: &str, text: &str) {
    if !output.is_empty() {
        match format {
            "cue" => output.extend_from_slice(b"// ---\n"),
            "yaml" | "yml" => output.extend_from_slice(b"---\n"),
            _ => {}
        }
    }
    output.extend_from_slice(text.as_bytes());
}

fn formatted(text: &str) -> Result<String, CliError> {
    format_source(
        text,
        Options {
            simplify: true,
            ..Options::default()
        },
    )
    .map_err(|d| plain(format!("cannot format definition: {}", d[0].message)))
}

fn cue(value: &dyn ValueView, braces: bool) -> Result<String, CliError> {
    let mut options = CueOptions::all().with_attributes(true);
    options.top_level_braces = braces;
    Ok(CueExporter::new(options).export_to_string(value)?)
}

fn encode(encoding: Option<OutputFormatArg>, value: &dyn ValueView) -> Result<String, CliError> {
    let encoding = encoding.ok_or_else(|| plain("schema output requires a CUE package"))?;
    if ExportFormat::from(encoding) == ExportFormat::Cue {
        return cue(value, false);
    }
    Ok(super::render::exporter(encoding).export_to_string(value)?)
}

fn placed(
    ctx: &CliContext<'_>,
    args: &crate::args::ConversionArgs,
    files: &[crate::target::DataFileSpec],
) -> Result<String, CliError> {
    let paths = super::placement::Placement::new(&args.placement)?;
    let mut records = vec![];
    let fs = crate::target::stdin::WithStdin::new(&ctx.work_dir);
    for file in files {
        let docs = crate::target::parse_data_file(&ctx.work_dir, file, &fs)?;
        records.extend(paths.records(&ctx.work_dir, docs, None)?);
    }
    paths.render(&records, None)
}
