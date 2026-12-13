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
        let pos = file.byte_line_col(span.start);
        let name = match file.path() {
            "<eval-expr>" => Cow::Borrowed("--expression"),
            "<schema-expr>" => Cow::Borrowed("--schema"),
            "-" | "<stdin>" => Cow::Borrowed("-"),
            name if file.is_embedded() || name.starts_with('<') => Cow::Borrowed(name),
            name => {
                let path = rawarg::path(name);
                let relative = relative_path(self.cwd, &path);
                let path = relative.as_deref().unwrap_or(path.as_ref());
                Cow::Owned(crate::error::display_path(path).into_owned())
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
        if diag.code.as_deref() == Some(super::COMMAND_MESSAGE) {
            return writeln!(out, "{}", diag.message);
        }
        if diag.code.as_deref() == Some(super::CHOICE_HEADER) {
            return writeln!(out, "{}:", diag.message);
        }
        let Some((span, file)) = diag
            .primary_span()
            .and_then(|s| source_map.dyn_file(s.file).map(|f| (s, f)))
        else {
            return self.rich.render(diag, source_map, out);
        };
        if diag.severity != Severity::Error
            || self.terminal && !matches!(file.path(), "<eval-expr>" | "<schema-expr>")
        {
            return self.rich.render(diag, source_map, out);
        }
        writeln!(out, "{}:", self.message(diag))?;
        if !diag.secondary.is_empty()
            && diag.secondary.iter().all(|s| s.message.is_none())
            && !diag.message.contains("does not satisfy encoding/")
            && !diag.message.contains("error in call to encoding/")
            && (diag.message.contains("conflicting values ")
                || diag.message.ends_with("field is required but not present"))
        {
            // Conflict operands and required-field locations are peers.
            // Bound and index failures have a primary location that stays first.
            let mut locations = std::iter::once(span)
                .chain(diag.secondary.iter().map(|s| s.span))
                .filter_map(|s| {
                    source_map
                        .dyn_file(s.file)
                        .map(|f| (f.is_embedded(), s, self.location(f, s)))
                })
                .collect::<Vec<_>>();
            // CUE orders the absolute paths of loaded files before the
            // relative names supplied by the embed decoder.
            locations.sort_by(|(embedded_a, a, x), (embedded_b, b, y)| {
                if embedded_a != embedded_b {
                    embedded_a.cmp(embedded_b)
                } else if a.file == b.file {
                    a.start.cmp(&b.start)
                } else {
                    x.trim_start_matches("./").cmp(y.trim_start_matches("./"))
                }
            });
            locations.dedup_by(|a, b| a.2 == b.2);
            for (_, _, location) in locations {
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
