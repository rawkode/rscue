//! CUE locations for command output. Keep the interactive renderer for
//! terminals and for diagnostics without any source file.
use super::{DiagnosticRenderer, RichDiagnosticRenderer};
use rscue_core::{Diagnostic, DynSourceMap, Severity, SourceFile, Span, rawarg};
use rscue_loader::import_path::relative_path;
use std::{borrow::Cow, fmt, path::Path};

pub(crate) struct CommandRenderer<'a> {
    pub cwd: &'a Path,
    pub terminal: bool,
    pub rich: RichDiagnosticRenderer,
}

impl CommandRenderer<'_> {
    fn location(&self, file: &dyn SourceFile, span: Span) -> String {
        let mut pos = file.byte_line_col(span.start);
        let name = match file.path() {
            // The evaluator wraps selections in a hidden declaration. Hide
            // the wrapper and measure columns in the user's expression.
            "<eval-expr>" => {
                if pos.line == 1
                    && let Some((prefix, _)) = file.source().split_once(": (")
                {
                    pos.col = pos.col.saturating_sub(prefix.len() as u32 + 3).max(1);
                }
                Cow::Borrowed("--expression")
            }
            "<expr-check>" => Cow::Borrowed("--expression"),
            "-" | "<stdin>" => Cow::Borrowed("-"),
            name if name.starts_with('<') => Cow::Borrowed(name),
            name => {
                let path = rawarg::path(name);
                let relative = relative_path(self.cwd, &path);
                let path = relative.as_deref().unwrap_or(path.as_ref());
                let text = rawarg::decode(path.as_os_str());
                if path == Path::new("-")
                    || path.is_absolute()
                    || path.starts_with("..")
                    || path.starts_with(".")
                {
                    Cow::Owned(text.into_owned())
                } else {
                    Cow::Owned(format!("./{text}"))
                }
            }
        };
        format!("{name}:{}:{}", pos.line, pos.col)
    }

    fn message<'a>(&self, diag: &'a Diagnostic) -> Cow<'a, str> {
        if let Some(name) = diag
            .message
            .strip_prefix("reference '")
            .and_then(|s| s.strip_suffix("' not found"))
        {
            return Cow::Owned(format!("reference \"{name}\" not found"));
        }
        Cow::Borrowed(&diag.message)
    }
}

impl DiagnosticRenderer for CommandRenderer<'_> {
    fn render(
        &self,
        diag: &Diagnostic,
        source_map: &dyn DynSourceMap,
        out: &mut dyn fmt::Write,
    ) -> fmt::Result {
        if diag.code.as_deref() == Some(super::CHOICE_HEADER) {
            return writeln!(out, "{}:", diag.message);
        }
        let Some((span, file)) = diag
            .primary_span()
            .and_then(|s| source_map.dyn_file(s.file).map(|f| (s, f)))
        else {
            return self.rich.render(diag, source_map, out);
        };
        if diag.severity != Severity::Error || self.terminal && file.path() != "<eval-expr>" {
            return self.rich.render(diag, source_map, out);
        }
        writeln!(out, "{}:", self.message(diag))?;
        if !diag.secondary.is_empty()
            && diag.secondary.iter().all(|s| s.message.is_none())
            && diag.message.contains("conflicting values ")
        {
            // Conflict operands are peers. Their presentation is independent
            // of package load order. Bound and index failures have a primary
            // location instead, which must stay first.
            let mut locations = std::iter::once(span)
                .chain(diag.secondary.iter().map(|s| s.span))
                .filter_map(|s| {
                    source_map
                        .dyn_file(s.file)
                        .map(|f| (s, self.location(f, s)))
                })
                .collect::<Vec<_>>();
            locations.sort_by(|(a, x), (b, y)| {
                if a.file == b.file {
                    a.start.cmp(&b.start)
                } else {
                    x.trim_start_matches("./").cmp(y.trim_start_matches("./"))
                }
            });
            locations.dedup_by(|a, b| a.1 == b.1);
            for (_, location) in locations {
                writeln!(out, "    {location}")?;
            }
        } else {
            writeln!(out, "    {}", self.location(file, span))?;
            for secondary in &diag.secondary {
                if let Some(file) = source_map.dyn_file(secondary.span.file) {
                    write!(out, "    {}", self.location(file, secondary.span))?;
                    if let Some(label) = &secondary.message {
                        write!(out, ": {label}")?;
                    }
                    writeln!(out)?;
                }
            }
        }
        for note in &diag.notes {
            writeln!(out, "    {note}")?;
        }
        Ok(())
    }
}
