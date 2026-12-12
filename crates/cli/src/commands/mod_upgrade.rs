//! Upgrade a module's language version only after all selected sources are ready.
use rscue_core::OsFileSystem;
use rscue_loader::{CueModFileParser, MODULE_FILE, ModFileParser, cueversion, semver};
use std::cmp::Ordering;

use super::migration::Plan;
use super::mod_common::plain;
use super::module_root::find_module_root;
use super::rewrite::Source;
use crate::args::ModUpgradeArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct ModUpgradeCommand(pub ModUpgradeArgs);

impl CliCommand for ModUpgradeCommand {
    fn name(&self) -> &'static str {
        "mod upgrade"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let target = &self.0.version;
        if !semver::is_valid(target) {
            return Err(plain(format!(
                "invalid version {target:?}; must be valid semantic version (see http://semver.org)"
            )));
        }
        let latest = cueversion::LANGUAGE_VERSION;
        if semver::compare(target, latest).is_gt() {
            return Err(plain(format!(
                "language version {target} is too new for this cue, which supports up to {latest}"
            )));
        }
        let root = find_module_root(&OsFileSystem, &ctx.work_dir)?.canonicalize()?;
        let src = Source::read(&root.join(MODULE_FILE))?;
        let mut module = CueModFileParser.parse_non_strict(&src.path, &src.text())?;
        let language = module
            .language
            .as_mut()
            .ok_or_else(|| plain("no language version in module.cue; run 'cue mod fix'"))?;
        let current = std::mem::replace(&mut language.version, target.clone());
        match semver::compare(target, &current) {
            Ordering::Greater => {}
            Ordering::Equal => {
                ctx.stderr
                    .write_str(&format!("module is already at {current}\n"))?;
                return Ok(0);
            }
            Ordering::Less => {
                return Err(plain(format!(
                    "version {target} is older than the module's {current}"
                )));
            }
        }
        let next = module.format_checked()?;
        let plan = Plan::upgrade(&current, target);
        let mut report = plan.prepare(ctx, &root, &[])?;
        let failed = report.failed;
        let skipped = report.skipped;
        if failed > 0 && !self.0.force {
            ctx.stderr.write_str(&format!(
                "mod upgrade: {failed} file(s) could not be converted; nothing written, language version left at {current}\n{}    to upgrade anyway, leaving those files invalid at {target}:\n        cue mod upgrade --force {target}\n",
                plan.advice()))?;
            return Ok(1);
        }
        report.changes.add(src, next);
        if let Err(error) = report.changes.write() {
            return Err(plain(format!(
                "{error}\nmod upgrade: 1 file(s) could not be written; language version left at {current}"
            )));
        }
        if failed > 0 {
            let extra = if skipped == 0 {
                String::new()
            } else {
                format!(", {skipped} skipped")
            };
            ctx.stderr.write_str(&format!("mod upgrade: {failed} file(s) could not be converted{extra}; language version set to {target} (--force)\n"))?;
        } else if skipped > 0 {
            ctx.stderr.write_str(&format!(
                "mod upgrade: language version set to {target}; {skipped} file(s) skipped\n"
            ))?;
        }
        if !report.review.is_empty() {
            ctx.stderr.write_str(&format!(
                "mod upgrade: review the TODO(cue-fix) comments the rewrite added in: {}\n",
                report.review.join(", ")
            ))?;
        }
        Ok(i32::from(failed > 0))
    }
}
