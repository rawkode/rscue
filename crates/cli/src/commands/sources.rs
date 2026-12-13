//! Package files for source-preserving commands. Resolve imports and build
//! constraints through the regular loader and reuse its graph for trial edits.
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
use crate::output::FileSink;
use crate::target::stdin::WithStdin;
use crate::traits::{CliContext, OutputSink};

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
        options.load_options.use_working_module = true;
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
        Self::check_output(ctx, out)
    }

    pub(super) fn evaluate_with_embeds(
        &self,
        ctx: &mut CliContext<'_>,
        expressions: &[String],
        embeds: &mut rscue_evaluator::embed::EmbeddedValues,
    ) -> Result<EvalOutput, CliError> {
        let out = CueEvaluator::new().eval_expressions_with_embeds(
            &self.graph,
            self.map.clone(),
            &rscue_core::OsFileSystem,
            &self.options,
            expressions,
            embeds,
        )?;
        Self::check_output(ctx, out)
    }

    fn check_output(ctx: &mut CliContext<'_>, out: EvalOutput) -> Result<EvalOutput, CliError> {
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
    write_output_with(ctx, path, force, OutputKind::Regular, |sink| {
        sink.write_bytes(bytes)
    })
}

/// Generated filenames must never accidentally target a named pipe.
pub(super) enum OutputKind {
    Regular,
    Explicit,
}

/// Stage regular files beside their destination. A parallel command can
/// create the destination after the metadata check, so commit with a
/// no-clobber operation whenever the caller did not request replacement.
pub(super) fn write_output_with(
    ctx: &mut CliContext<'_>,
    path: Option<&Path>,
    force: bool,
    _kind: OutputKind,
    emit: impl FnOnce(&mut dyn OutputSink) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let Some(name) = path.filter(|p| *p != Path::new("-")) else {
        emit(ctx.stdout)?;
        return ctx.stdout.flush();
    };
    let path = ctx.work_dir.join(name);
    let err = |msg: &str| plain(format!("error writing {:?}: {msg}", name.as_os_str()));
    let existing = match path.symlink_metadata() {
        #[cfg(unix)]
        Ok(metadata)
            if {
                use std::os::unix::fs::FileTypeExt;
                let kind = metadata.file_type();
                matches!(_kind, OutputKind::Explicit) && (kind.is_fifo() || kind.is_char_device())
            } =>
        {
            // A pipe or device is a stream. Never create, truncate or replace it.
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|e| path_error("open", name, e))?;
            let mut sink = FileSink::from_file(path, file);
            emit(&mut sink)?;
            return sink.flush();
        }
        Ok(_) if !force => return Err(err("file already exists")),
        Ok(metadata) if !metadata.is_file() => return Err(err("not a regular file")),
        Ok(metadata) if metadata.permissions().readonly() => return Err(err("permission denied")),
        Ok(metadata) => Some(metadata.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(path_error("stat", name, e)),
    };
    let temp = NamedTempFile::new_in(path.parent().unwrap_or(&ctx.work_dir))
        .map_err(|e| path_error("create temporary file for", name, e))?;
    let (file, temp) = temp.into_parts();
    let mut sink = FileSink::from_file(path.clone(), file);
    emit(&mut sink)?;
    sink.flush()?;
    drop(sink);
    if let Some(mode) = existing {
        std::fs::set_permissions(&temp, mode)?;
    }
    if force {
        temp.persist(&path)
    } else {
        temp.persist_noclobber(&path)
    }
    .map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            err("file already exists")
        } else {
            path_error("write", name, e.error)
        }
    })
}
