//! Generate CUE schemas from Go and Kubernetes. Package lookup, declaration
//! filtering and translation are separate so validation precedes file writes.
mod crd;
mod discover;
mod emit;
mod options;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{generated, mod_common::plain, module_root, schema, sources};
use crate::args::{GetArgs, GetLanguage};
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};
use discover::Graph;
use options::Options;

pub struct GetCommand(pub GetArgs);

impl CliCommand for GetCommand {
    fn name(&self) -> &'static str {
        "get"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = match &self.0.command {
            GetLanguage::Crd(args) => return crd::run(ctx, args),
            GetLanguage::Go(args) => args,
        };
        let version = sources::fallback_version(args.language_version.as_deref())?;
        if args.local && args.outfile.is_some() {
            return Err(plain("--local and --outfile are mutually exclusive"));
        }
        if let Some(name) = &args.package
            && !rscue_loader::import_path::is_valid_cue_package_ident(name)
        {
            return Err(plain(format!("invalid package name {name:?}")));
        }
        if args.exclude.is_some() {
            ctx.stderr
                .write_str("Flag --exclude has been deprecated, use --omit instead\n")?;
        }
        let options = Options::new(args)?;
        let graph = Graph::load(&ctx.work_dir, &args.packages, &version)?;
        if args.outfile.is_some() && graph.packages.values().filter(|p| p.direct).count() != 1 {
            return Err(plain("--outfile only allows for one package"));
        }
        options.check(&graph)?;
        let mut outputs = BTreeMap::<PathBuf, (String, bool)>::new();
        for package in graph.packages.values() {
            if package.path == "cuelang.org/go/cue" && !package.direct {
                continue;
            }
            if args.outfile.is_some() && !package.direct {
                continue;
            }
            let local = package.local && args.local;
            let directory = if args.outfile.is_some() || local {
                package.dir.clone()
            } else {
                module_root::find_module_root(&rscue_core::OsFileSystem, &ctx.work_dir)?;
                generated::directory(&graph.root, &package.path)?
            };
            for (name, text) in emit::generate(&graph, package, &options)? {
                let path = args.outfile.clone().unwrap_or_else(|| directory.join(name));
                if path != Path::new("-") && !path.extension().is_some_and(|ext| ext == "cue") {
                    return Err(plain("Go output must be a .cue file or -"));
                }
                let generated = !local && args.outfile.is_none();
                if outputs.insert(path.clone(), (text, generated)).is_some() {
                    return Err(plain(format!(
                        "multiple generated files for {}",
                        path.display()
                    )));
                }
            }
        }
        for (path, (text, generated)) in outputs {
            if generated {
                generated::prepare(&graph.root, &path)?;
            }
            if args.verbose {
                ctx.stderr
                    .write_str(&format!("writing {}\n", path.display()))?;
            }
            if std::fs::read(ctx.work_dir.join(&path)).ok().as_deref() != Some(text.as_bytes())
                || path == Path::new("-")
            {
                sources::write_output(ctx, Some(&path), true, text.as_bytes())?;
            }
        }
        Ok(0)
    }
}

fn unquote(text: &str) -> String {
    if let Some(raw) = text
        .strip_prefix('\x60')
        .and_then(|s| s.strip_suffix('\x60'))
    {
        return raw.to_owned();
    }
    serde_json::from_str(text).unwrap_or_else(|_| text.to_owned())
}
