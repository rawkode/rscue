//! Package files for source-preserving commands. Resolve imports and build
//! constraints through the regular loader and reuse its graph for trial edits.
use std::io::Write;
use std::path::Path;

use rscue_core::{FileId, InMemorySourceMap, Severity, SourceFile, SourceMap, VecDiagnosticSink};
use rscue_evaluator::{CueEvaluator, EvalOptions, EvalOutput};
use rscue_loader::{
    CueModFileParser, CueModuleRegistry, CuePackageLoader, DefaultBuildFilter, FastHeaderScanner,
    LoadResult, PackageLoader, UreqOciRegistryClient, cueversion,
};
use tempfile::NamedTempFile;

use super::mod_common::plain;
use crate::diag::collect_value_diagnostics;
use crate::error::{CliError, path_error};
use crate::target::stdin::WithStdin;
use crate::traits::CliContext;

pub(super) fn fallback_version(version: Option<&str>) -> Result<String, CliError> {
    let version = version.unwrap_or(cueversion::LANGUAGE_VERSION);
    cueversion::check_language_version(version).map_err(plain)?;
    Ok(version.to_owned())
}

pub(super) struct Sources {
    pub graph: LoadResult,
    pub map: InMemorySourceMap,
    pub options: EvalOptions,
}

impl Sources {
    pub fn load(
        ctx: &mut CliContext<'_>,
        inputs: &[String],
        mut options: EvalOptions,
    ) -> Result<Self, CliError> {
        options.fallback_language_version = Some(fallback_version(
            options.fallback_language_version.as_deref(),
        )?);
        let fs = WithStdin::new(&ctx.work_dir);
        let mut loader = CuePackageLoader::new(
            CueModuleRegistry::new(
                &fs,
                CueModFileParser,
                UreqOciRegistryClient::default(),
                true,
            ),
            FastHeaderScanner,
            CueModFileParser,
            DefaultBuildFilter,
        );
        let mut map = InMemorySourceMap::new();
        let mut diags = VecDiagnosticSink::new();
        let mut args: Vec<_> = inputs.iter().map(String::as_str).collect();
        if args.is_empty() {
            args.push(".");
        }
        let graph = loader.load_args(
            &ctx.work_dir,
            &args,
            &options.effective_load_options(),
            &mut map,
            &mut diags,
        )?;
        if diags
            .diagnostics()
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            ctx.emit_diagnostics(diags.diagnostics(), &map)?;
            return Err(CliError::Reported {
                count: diags.diagnostics().len(),
            });
        }
        Ok(Self {
            graph,
            map,
            options,
        })
    }

    pub fn text(&self, id: FileId) -> &str {
        self.map.get_file(id).expect("loaded file ID").source()
    }

    pub fn evaluate(
        &self,
        ctx: &mut CliContext<'_>,
        expressions: &[String],
    ) -> Result<EvalOutput, CliError> {
        let out = CueEvaluator::new().eval_expressions(
            &self.graph,
            self.map.clone(),
            &rscue_core::OsFileSystem,
            &self.options,
            expressions,
        )?;
        let mut errors: Vec<_> = out
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .cloned()
            .collect();
        for (_, val) in &out.roots {
            errors.extend(collect_value_diagnostics(val, false).hard_errors);
        }
        if !errors.is_empty() {
            ctx.emit_diagnostics(&errors, &out.source_map)?;
            return Err(CliError::Reported {
                count: errors.len(),
            });
        }
        Ok(out)
    }
}

/// Never truncate a destination until the whole document has been encoded.
/// A dangling symlink or directory is never a regular output file.
pub(super) fn write_output(
    ctx: &mut CliContext<'_>,
    path: Option<&Path>,
    force: bool,
    bytes: &[u8],
) -> Result<(), CliError> {
    let Some(name) = path.filter(|p| *p != Path::new("-")) else {
        ctx.stdout.write_bytes(bytes)?;
        return ctx.stdout.flush();
    };
    let path = ctx.work_dir.join(name);
    let err = |msg: &str| plain(format!("error writing {:?}: {msg}", name.as_os_str()));
    let existing = match path.symlink_metadata() {
        Ok(_) if !force => return Err(err("file already exists")),
        Ok(metadata) if !metadata.is_file() => return Err(err("not a regular file")),
        Ok(metadata) if metadata.permissions().readonly() => return Err(err("permission denied")),
        Ok(metadata) => Some(metadata.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(path_error("stat", name, e)),
    };
    let mut temp = NamedTempFile::new_in(path.parent().unwrap_or(&ctx.work_dir))
        .map_err(|e| path_error("create temporary file for", name, e))?;
    temp.write_all(bytes)?;
    if let Some(mode) = existing {
        temp.as_file().set_permissions(mode)?;
    }
    if force {
        temp.persist(&path)
    } else {
        temp.persist_noclobber(&path)
    }
    .map_err(|e| path_error("write", name, e.error))?;
    Ok(())
}
