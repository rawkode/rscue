//! Apply a source migration without changing the module's declared version.
use rscue_core::OsFileSystem;
use rscue_loader::{CueModFileParser, MODULE_FILE, ModFileParser, cueversion};
use rscue_parser::format::Options;

use super::migration::Plan;
use super::mod_common::plain;
use super::module_root::find_module_root;
use super::rewrite::Source;
use crate::args::FixArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct FixCommand(pub FixArgs);

impl CliCommand for FixCommand {
    fn name(&self) -> &'static str {
        "fix"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        let fallback = args
            .language_version
            .as_deref()
            .unwrap_or(cueversion::LANGUAGE_VERSION);
        cueversion::check_language_version(fallback).map_err(plain)?;
        let (root, version) = match find_module_root(&OsFileSystem, &ctx.work_dir) {
            Ok(root) if !args.inputs.is_empty() && !root.join(MODULE_FILE).try_exists()? => {
                (ctx.work_dir.clone(), fallback.to_owned())
            }
            Ok(root) => {
                let src = Source::read(&root.join(MODULE_FILE))?;
                let module = CueModFileParser.parse_non_strict(&src.path, &src.text())?;
                (
                    root,
                    module
                        .language
                        .map(|l| l.version)
                        .unwrap_or_else(|| fallback.to_owned()),
                )
            }
            Err(CliError::Plain(e)) if e == "module root not found" && !args.inputs.is_empty() => {
                (ctx.work_dir.clone(), fallback.to_owned())
            }
            Err(e) => return Err(e),
        };
        let plan = Plan::fix(
            &version,
            &args.experiments,
            Options {
                simplify: args.simplify,
                remove_list_commas: args.remove_list_commas,
                ..Options::default()
            },
        )
        .map_err(|err| {
            super::migration::experiment_error(err, &ctx.work_dir, &args.inputs, &version)
        })?;
        let report = plan.prepare(ctx, &root, &args.inputs)?;
        if report.failed == 0 || args.force {
            report.changes.write()?;
        }
        Ok(i32::from(report.failed != 0))
    }
}
