//! Shared source editing for commands which operate on CUE syntax instead of values.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rscue_core::{FileId, Severity, Span, VecDiagnosticSink, decode_source};
use rscue_parser::{AstArena, File};
use tempfile::NamedTempFile;

use super::mod_common::plain;
use crate::error::{CliError, path_error};

/// Source spans are offsets in decoded UTF-8. Keep the original bytes to detect edits
/// made while other files are being parsed and to leave unmodified encodings intact.
pub(super) struct Source {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

impl Source {
    pub fn read(path: &Path) -> Result<Self, CliError> {
        let bytes = fs::read(path).map_err(|e| path_error("read", path, e))?;
        Ok(Self {
            path: path.to_owned(),
            bytes,
        })
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        decode_source(&self.bytes)
    }

    pub fn parse(&self) -> Result<(File, AstArena), CliError> {
        let text = self.text();
        let mut diagnostics = VecDiagnosticSink::new();
        let ast = rscue_parser::parse_file(FileId::new(0), &text, &mut diagnostics);
        if let Some(error) = diagnostics
            .diagnostics()
            .iter()
            .find(|d| d.severity == Severity::Error)
        {
            let (offset, message) = rscue_loader::syntax::describe(&text, error);
            let (line, col) = rscue_loader::syntax::line_column(&text, offset);
            return Err(plain(format!(
                "{}:{line}:{col}: {}",
                self.path.display(),
                message
            )));
        }
        Ok(ast)
    }
}

/// Apply non-overlapping AST edits in one pass, preserving comments and untouched literals.
pub(super) fn apply(text: &str, mut edits: Vec<(Span, String)>) -> Result<String, CliError> {
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    let mut output = String::with_capacity(text.len());
    let mut offset = 0;
    for (span, replacement) in edits {
        output.push_str(
            text.get(offset..span.start as usize)
                .ok_or_else(|| plain("overlapping or invalid source edits"))?,
        );
        output.push_str(&replacement);
        offset = span.end as usize;
    }
    output.push_str(
        text.get(offset..)
            .ok_or_else(|| plain("invalid source edit"))?,
    );
    Ok(output)
}

/// Plan all edits, stage them on the same filesystem and replace files in order.
/// The module file must be last so it never advertises an unfinished conversion.
#[derive(Default)]
pub(super) struct Changes(Vec<(Source, String)>);

impl Changes {
    pub fn add(&mut self, source: Source, next: String) {
        if source.text() != next {
            self.0.push((source, next));
        }
    }

    pub fn write(self) -> Result<(), CliError> {
        let mut staged = Vec::with_capacity(self.0.len());
        for (source, next) in self.0 {
            let path = &source.path;
            let metadata = fs::symlink_metadata(path).map_err(|e| path_error("stat", path, e))?;
            if metadata.permissions().readonly() {
                return Err(path_error(
                    "open",
                    path,
                    std::io::ErrorKind::PermissionDenied.into(),
                ));
            }
            if !metadata.is_file() {
                return Err(plain(format!(
                    "cannot replace {}: not a writable regular file",
                    path.display()
                )));
            }
            let mut file = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
                .map_err(|e| path_error("create temporary file for", path, e))?;
            file.write_all(next.as_bytes())
                .map_err(|e| path_error("write", path, e))?;
            file.as_file()
                .set_permissions(metadata.permissions())
                .map_err(|e| path_error("chmod", path, e))?;
            staged.push((source, file));
        }
        for (source, _) in &staged {
            let path = &source.path;
            if fs::read(path).map_err(|e| path_error("read", path, e))? != source.bytes {
                return Err(plain(format!(
                    "{} changed while being rewritten",
                    path.display()
                )));
            }
        }
        for (source, file) in staged {
            file.persist(&source.path)
                .map_err(|e| path_error("rename", &source.path, e.error))?;
        }
        Ok(())
    }
}

/// Enumerate files in a single module without following links or crossing module roots.
pub(super) fn module_files(root: &Path) -> Result<Vec<PathBuf>, CliError> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| path_error("read", &dir, e))? {
            let entry = entry.map_err(|e| path_error("read", &dir, e))?;
            let name = entry.file_name();
            if name == "cue.mod" || name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| path_error("stat", &path, e))?;
            if kind.is_dir() {
                if !path
                    .join("cue.mod")
                    .try_exists()
                    .map_err(|e| path_error("stat", &path, e))?
                {
                    pending.push(path);
                }
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "cue") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Resolve local files, package directories and recursive package patterns. No package
/// evaluation or network access is necessary to edit files with unresolved imports.
pub(super) fn targets(
    cwd: &Path,
    inputs: &[String],
    files: bool,
) -> Result<Vec<PathBuf>, CliError> {
    use rscue_core::rawarg;
    use rscue_loader::clean_path;
    let mut paths = vec![];
    let mut cue = false;
    let mut inputs = inputs.iter().map(String::as_str).peekable();
    let default = inputs.peek().is_none().then_some(".");
    for input in default.into_iter().chain(inputs) {
        if input == "-" {
            paths.push(PathBuf::from("-"));
            continue;
        }
        if input == "cue:" {
            cue = true;
            continue;
        }
        if files && input.contains("...") {
            return Err(plain("cannot use \"...\" in --files mode"));
        }
        let pattern = input == "..." || input.ends_with("/...");
        let base = input.strip_suffix("...").unwrap_or(input);
        let path = clean_path(&cwd.join(rawarg::path(base)));
        if path.is_dir() {
            walk_dir(&path, files || pattern, files, &mut paths)?;
        } else {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if !cue && ext != "cue" {
                if !files && matches!(ext, "json" | "jsonl" | "yaml" | "yml" | "toml" | "txt") {
                    continue;
                }
                if !ext.is_empty() {
                    return Err(plain(format!("unknown file extension .{ext}: {input}")));
                }
                if !files {
                    return Err(plain(format!("cannot find package {input:?}")));
                }
            }
            paths.push(path);
        }
    }
    if !files {
        paths.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    Ok(paths)
}

fn walk_dir(
    dir: &Path,
    recurse: bool,
    files: bool,
    paths: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    let mut entries = fs::read_dir(dir)
        .and_then(|r| r.collect::<Result<Vec<_>, _>>())
        .map_err(|e| path_error("read", dir, e))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| path_error("stat", &path, e))?;
        let name = entry.file_name();
        let hidden = matches!(name.as_encoded_bytes().first(), Some(b'.' | b'_'));
        if kind.is_dir()
            && recurse
            && !hidden
            && name != "cue.mod"
            && (files || !path.join("cue.mod").exists())
        {
            walk_dir(&path, true, files, paths)?;
        } else if kind.is_file()
            && (files || !hidden)
            && path.extension().is_some_and(|ext| ext == "cue")
        {
            paths.push(path);
        }
    }
    Ok(())
}

pub(super) fn input(path: &Path) -> Result<Source, CliError> {
    use std::io::Read;
    if path == Path::new("-") {
        let mut bytes = vec![];
        std::io::stdin().read_to_end(&mut bytes)?;
        Ok(Source {
            path: path.to_owned(),
            bytes,
        })
    } else {
        Source::read(path)
    }
}

pub(super) fn display_path<'a>(path: &'a Path, cwd: &Path) -> std::borrow::Cow<'a, str> {
    rscue_core::rawarg::decode(path.strip_prefix(cwd).unwrap_or(path).as_os_str())
}
