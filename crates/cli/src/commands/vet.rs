//! `rscue vet` subcommand implementation.

use rscue_core::{Diagnostic, Severity, Span};
use rscue_evaluator::{EvalOptions, TagBinding};

use crate::args::VetArgs;
use crate::diag::collect_value_diagnostics;
use crate::error::CliError;
use crate::target::{EvalRequest, ValidationAction, evaluate_command};
use crate::traits::{CliCommand, CliContext, ExecutionMode};

/// Executes `rscue vet`.
#[derive(Clone, Debug)]
pub struct VetCommand {
    pub args: VetArgs,
    pub all_errors: bool,
}

impl VetCommand {
    pub fn new(args: VetArgs, all_errors: bool) -> Self {
        Self { args, all_errors }
    }
}

impl CliCommand for VetCommand {
    fn name(&self) -> &'static str {
        "vet"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        self.execute_with_mode(ctx, ExecutionMode::Embedded)
    }

    fn execute_with_mode(
        &self,
        ctx: &mut CliContext<'_>,
        mode: ExecutionMode,
    ) -> Result<i32, CliError> {
        let check_concrete = self.args.concrete != Some(false);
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
            concrete: check_concrete,
            all_definitions: false,
            expression: None,
            package_name: self.args.package.clone(),
            skip_teardown: mode == ExecutionMode::OneShot,
            ..EvalOptions::default()
        };

        let mut value_errors = Vec::new();
        let mut incomplete_instances = false;
        let mut validate = |val: &rscue_evaluator::EvaluatedValue, input: Option<Span>| {
            let mut collected = collect_value_diagnostics(val, true);
            if collected.is_clean() {
                return ValidationAction::Discard;
            }
            if let Some(span) = input {
                for error in &mut collected.incomplete_errors {
                    if error.message.ends_with("field is required but not present") {
                        if !error.span.is_dummy() {
                            error
                                .secondary
                                .push(rscue_core::SecondarySpan::bare(error.span));
                        }
                        error.span = span;
                    }
                }
            } else if self.args.concrete.is_none() && collected.has_incomplete_errors() {
                incomplete_instances = true;
            }
            // Each independent data record is a final instance unless -c=false
            // explicitly allows partial data. Keep document order across calls.
            let concrete = self.args.concrete.unwrap_or(input.is_some());
            let errors = collected.into_errors(concrete, self.all_errors);
            if errors.is_empty() {
                return ValidationAction::Discard;
            }
            value_errors.extend(errors);
            if self.all_errors {
                ValidationAction::RetainAll
            } else {
                ValidationAction::Retain
            }
        };
        let mut batch = evaluate_command(
            ctx,
            &EvalRequest {
                inputs: &self.args.inputs,
                eval_options: &eval_options,
                expressions: &[],
                schemas: &self.args.schemas,
                independent_data_docs: true,
                require_schema_for_data: true,
            },
            &self.args.placement,
            Some(&mut validate),
        )?;

        let mut hard_errors: Vec<Diagnostic> = batch
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .cloned()
            .collect();
        for (_, val) in &batch.items {
            validate(val, None);
        }
        hard_errors.extend(value_errors);
        if !hard_errors.is_empty() {
            batch.locate_errors(&mut hard_errors);
            ctx.emit_diagnostics(&hard_errors, &batch.source_map)?;
            return Err(CliError::Reported {
                count: hard_errors.len(),
            });
        }

        if incomplete_instances {
            return Err(CliError::Plain(
                "some instances are incomplete; use the -c flag to show errors or -c=false to allow incomplete instances".into(),
            ));
        }
        Ok(0)
    }
}
