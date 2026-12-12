//! Format source or preview it without evaluating the package.

use std::fmt::Write;
use std::path::Path;

use rscue_loader::cueversion;
use rscue_parser::format::{Options, format_source};
use similar::TextDiff;

use super::mod_common::plain;
use super::rewrite::{self, Changes};
use crate::args::FmtArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct FmtCommand(pub FmtArgs);

impl CliCommand for FmtCommand {
    fn name(&self) -> &'static str {
        "fmt"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        if let Some(version) = &args.language_version {
            if args.files {
                return Err(plain("cannot combine --files with --language-version"));
            }
            cueversion::check_language_version(version).map_err(plain)?;
        }
        let align = !std::env::var("CUE_EXPERIMENT")
            .unwrap_or_default()
            .split(',')
            .any(|e| matches!(e, "formatv2=0" | "formatv2=false" | "noformatv2"));
        let options = Options {
            simplify: args.simplify,
            align,
            ..Options::default()
        };
        let mut changes = Changes::default();
        let mut count = 0;
        for path in rewrite::targets(&ctx.work_dir, &args.inputs, args.files)? {
            let name = rewrite::display_path(&path, &ctx.work_dir);
            let input = rewrite::input(&path)?;
            let src = input.text();
            let formatted = format_source(&src, options).map_err(|errors| {
                let first = &errors[0];
                let (offset, message) = rscue_loader::syntax::describe(&src, first);
                let (line, col) = rscue_loader::syntax::line_column(&src, offset);
                let prefix = if name == "-"
                    || name.starts_with('.')
                    || Path::new(name.as_ref()).is_absolute()
                {
                    ""
                } else {
                    "./"
                };
                plain(format!("{}:\n    {prefix}{name}:{line}:{col}", message))
            })?;
            if src != formatted {
                count += 1;
                if args.diff {
                    ctx.stdout.write_str(&diff(&name, &src, &formatted))?;
                } else if args.check {
                    ctx.stdout.write_str(&format!("{name}\n"))?;
                }
            }
            if !args.diff && !args.check {
                if name == "-" {
                    ctx.stdout.write_str(&formatted)?;
                } else {
                    changes.add(input, formatted);
                }
            }
        }
        changes.write()?;
        Ok(i32::from(args.check && count > 0))
    }
}

/// Go CUE prints both counts even for single-line hunks.
pub(super) fn diff(name: &str, before: &str, after: &str) -> String {
    let mut text = format!("diff {name}.orig {name}\n--- {name}.orig\n+++ {name}\n");
    let diff = TextDiff::from_lines(before, after);
    for group in diff.grouped_ops(3) {
        let Some((first, last)) = group.first().zip(group.last()) else {
            continue;
        };
        let old = first.old_range().start..last.old_range().end;
        let new = first.new_range().start..last.new_range().end;
        writeln!(
            text,
            "@@ -{},{} +{},{} @@",
            old.start + usize::from(!old.is_empty()),
            old.len(),
            new.start + usize::from(!new.is_empty()),
            new.len()
        )
        .unwrap();
        for op in group {
            for change in diff.iter_changes(&op) {
                write!(text, "{}{}", change.tag(), change.value()).unwrap();
                if change.missing_newline() {
                    text.push_str("\n\\ No newline at end of file\n");
                }
            }
        }
    }
    text.push('\n');
    text
}
