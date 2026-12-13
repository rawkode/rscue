//! `rscue export` subcommand implementation.

use rscue_evaluator::{EvalOptions, TagBinding};
use rscue_export::{AnyExporter, CueExporter, CueOptions, ExportFormat, JsonOptions};

use super::render::{BatchRenderPlan, OutputMode, OutputTarget, output_target, render_batch};
use crate::args::{ExportArgs, OutputFormatArg};
use crate::error::CliError;
use crate::target::{EvalRequest, evaluate_command};
use crate::traits::{CliCommand, CliContext, ExecutionMode};

/// Executes `rscue export`.
#[derive(Clone, Debug)]
pub struct ExportCommand {
    pub args: ExportArgs,
    pub all_errors: bool,
}

impl ExportCommand {
    pub fn new(args: ExportArgs, all_errors: bool) -> Self {
        Self { args, all_errors }
    }
}

impl CliCommand for ExportCommand {
    fn name(&self) -> &'static str {
        "export"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        self.execute_with_mode(ctx, ExecutionMode::Embedded)
    }

    fn execute_with_mode(
        &self,
        ctx: &mut CliContext<'_>,
        mode: ExecutionMode,
    ) -> Result<i32, CliError> {
        let OutputTarget {
            encoding,
            path: outfile,
            ..
        } = output_target(
            self.args.out,
            self.args.outfile.as_deref(),
            OutputMode::Export,
        )?;
        let (encoding, protobuf) = encoding.data_encoding();
        let format = ExportFormat::from(encoding);
        let eval_options = EvalOptions {
            go_cue_018_compat: self.args.go_cue_018_compat,
            check_unused: true,
            fallback_language_version: Some(super::sources::fallback_version(
                self.args.language_version.as_deref(),
            )?),
            tags: self
                .args
                .inject
                .iter()
                .map(|s| TagBinding::parse(s))
                .collect(),
            inject_vars: self.args.inject_vars,
            include_tests: self.args.tests,
            include_tools: self.args.tools,
            concrete: true,
            all_definitions: false,
            expression: None,
            package_name: self.args.package.clone().filter(|_| !self.args.force),
            skip_teardown: mode == ExecutionMode::OneShot,
            retain_field_docs: encoding == OutputFormatArg::Cue,
            export_data_only: matches!(
                format,
                ExportFormat::Json
                    | ExportFormat::Yaml
                    | ExportFormat::Toml
                    | ExportFormat::Text
                    | ExportFormat::Binary
            ),
            ..EvalOptions::default()
        };

        let request = EvalRequest {
            inputs: &self.args.inputs,
            eval_options: &eval_options,
            expressions: &self.args.expressions,
            schemas: &self.args.schemas,
            independent_data_docs: self.args.placement.merge == Some(false),
            require_schema_for_data: false,
        };
        if let crate::args::OutputFormatArg::Schema(output) = encoding {
            return super::schema::write(
                ctx,
                request,
                &self.args.placement,
                output,
                outfile,
                self.args.force,
                OutputMode::Export,
            );
        }
        let mut batch = evaluate_command(ctx, &request, &self.args.placement, None)?;

        let mut plan = BatchRenderPlan::new(encoding, true);
        plan.protobuf = protobuf;
        match format {
            ExportFormat::Cue => {
                plan.package_header = self.args.package.as_deref().filter(|pkg| !pkg.is_empty());
                plan.exporter = AnyExporter::Cue(
                    CueExporter::new(
                        CueOptions::export()
                            .with_use_tabs(true)
                            .with_attributes(protobuf),
                    )
                    .with_cli_layout(true)
                    .with_documentation(encoding != OutputFormatArg::CueCompact),
                );
            }
            ExportFormat::Json => {
                let options = if self.args.compact || encoding == OutputFormatArg::JsonCompact {
                    JsonOptions::compact().with_trailing_newline(true)
                } else {
                    JsonOptions::pretty()
                };
                plan.exporter = AnyExporter::Json(rscue_export::JsonExporter::new(
                    options.with_escape_html(self.args.escape_html()),
                ));
            }
            _ => {}
        }

        let rendered = render_batch(
            ctx,
            &mut batch,
            &plan,
            self.all_errors,
            outfile,
            self.args.force,
        );
        if mode == ExecutionMode::OneShot {
            std::mem::forget(batch);
        }
        rendered?;
        Ok(0)
    }
}
