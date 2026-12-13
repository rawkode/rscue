//! `rscue eval` subcommand implementation.

use rscue_evaluator::{EvalOptions, TagBinding};
use rscue_export::{AnyExporter, CueExporter, CueOptions, ExportFormat};

use super::render::{BatchRenderPlan, OutputMode, OutputTarget, output_target, render_batch};
use crate::args::EvalArgs;
use crate::error::CliError;
use crate::target::{EvalRequest, evaluate_command};
use crate::traits::{CliCommand, CliContext, ExecutionMode};

/// Executes `rscue eval`.
#[derive(Clone, Debug)]
pub struct EvalCommand {
    pub args: EvalArgs,
    pub all_errors: bool,
}

impl EvalCommand {
    pub fn new(args: EvalArgs, all_errors: bool) -> Self {
        Self { args, all_errors }
    }
}

impl CliCommand for EvalCommand {
    fn name(&self) -> &'static str {
        "eval"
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
            OutputMode::Eval,
        )?;
        let (encoding, protobuf) = encoding.data_encoding();
        let format = ExportFormat::from(encoding);
        let require_concrete = self.args.is_concrete() || format.requires_concrete();

        let eval_options = EvalOptions {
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
            concrete: require_concrete,
            all_definitions: !self.args.is_concrete() && (self.args.all || self.args.show_hidden),
            expression: None,
            package_name: self.args.package.clone().filter(|_| !self.args.force),
            skip_teardown: mode == ExecutionMode::OneShot,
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
                OutputMode::Eval,
            );
        }
        let mut batch = evaluate_command(ctx, &request, &self.args.placement, None)?;

        let mut plan = BatchRenderPlan::new(encoding, require_concrete);
        plan.evaluate_all = true;
        plan.protobuf = protobuf && format != ExportFormat::Cue;
        if format == ExportFormat::Cue {
            let options = if self.args.is_concrete() {
                CueOptions::export()
            } else {
                CueOptions::eval()
                    .with_hidden(self.args.all || self.args.show_hidden)
                    .with_optional(self.args.all || self.args.show_optional)
            }
            .with_attributes(self.args.show_attributes);
            plan.exporter = AnyExporter::Cue(
                CueExporter::new(options.with_resolve_defaults(true))
                    .with_cli_layout(true)
                    .with_inline_errors(self.args.ignore),
            );
            plan.package_header = self.args.package.as_deref().filter(|pkg| !pkg.is_empty());
            plan.expression_headers = self.args.expressions.len() > 1;
        }

        render_batch(
            ctx,
            &mut batch,
            &plan,
            self.all_errors,
            outfile,
            self.args.force,
        )?;
        Ok(0)
    }
}
