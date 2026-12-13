//! Rich source-snippet diagnostic rendering and value validation collectors.

mod command;
pub(crate) use command::CommandRenderer;

use std::fmt;

use rscue_core::{
    BottomInfo, Diagnostic, DynSourceMap, Severity, SourceFile, Span, ValueKind, ValueView,
};
use rscue_export::ExportError;
use unicode_width::UnicodeWidthStr;

use crate::traits::DiagnosticRenderer;

/// Renders [`Diagnostic`] messages with `file:line:col`, source snippets, carets,
/// secondary spans, and notes using a [`DynSourceMap`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RichDiagnosticRenderer {
    use_color: bool,
}

impl RichDiagnosticRenderer {
    /// Creates a plain-text [`RichDiagnosticRenderer`].
    pub const fn new() -> Self {
        Self { use_color: false }
    }

    /// Enables or disables ANSI color escapes in rendered output.
    pub const fn with_color(mut self, use_color: bool) -> Self {
        self.use_color = use_color;
        self
    }

    fn write_header(
        &self,
        diag: &Diagnostic,
        out: &mut dyn fmt::Write,
    ) -> fmt::Result {
        let (color_start, label, color_end) = match (self.use_color, diag.severity) {
            (true, Severity::Error) => ("\x1b[1;31m", "error", "\x1b[0m"),
            (true, Severity::Warning) => ("\x1b[1;33m", "warning", "\x1b[0m"),
            (true, Severity::Note) => ("\x1b[1;36m", "note", "\x1b[0m"),
            (false, Severity::Error) => ("", "error", ""),
            (false, Severity::Warning) => ("", "warning", ""),
            (false, Severity::Note) => ("", "note", ""),
        };

        if let Some(code) = &diag.code {
            write!(out, "{color_start}{label}[{code}]{color_end}")?;
        } else {
            write!(out, "{color_start}{label}{color_end}")?;
        }
        if self.use_color {
            writeln!(out, "\x1b[1m: {}\x1b[0m", diag.message)
        } else {
            writeln!(out, ": {}", diag.message)
        }
    }

    fn write_snippet(
        &self,
        span: Span,
        arrow: &str,
        caret_char: char,
        label: Option<&str>,
        source_map: &dyn DynSourceMap,
        out: &mut dyn fmt::Write,
    ) -> fmt::Result {
        if span.is_dummy() {
            return Ok(());
        }
        let Some(file) = source_map.dyn_file(span.file) else {
            return Ok(());
        };

        let lc = file.line_col(span.start);
        let gutter_w = lc.line.to_string().len().max(2);

        if self.use_color {
            writeln!(
                out,
                "{:w$}\x1b[1;34m{arrow}\x1b[0m {}:{}:{}",
                "",
                file.path(),
                lc.line,
                lc.col,
                w = gutter_w
            )?;
        } else {
            writeln!(
                out,
                "{:w$}{arrow} {}:{}:{}",
                "",
                file.path(),
                lc.line,
                lc.col,
                w = gutter_w
            )?;
        }

        if let Some(line_text) = file.line_slice(lc.line) {
            let line_num = lc.line.to_string();
            let (prefix, marked) = split_snippet(file, span, lc.line, line_text);
            let mut column = gutter_w + 3;

            if self.use_color {
                writeln!(out, "{:w$} \x1b[1;34m|\x1b[0m", "", w = gutter_w)?;
                writeln!(out, "\x1b[1;34m{line_num:>gutter_w$} |\x1b[0m {line_text}")?;
                write!(out, "{:w$} \x1b[1;34m|\x1b[0m ", "", w = gutter_w)?;
            } else {
                writeln!(out, "{:w$} |", "", w = gutter_w)?;
                writeln!(out, "{line_num:>gutter_w$} | {line_text}")?;
                write!(out, "{:w$} | ", "", w = gutter_w)?;
            }

            // Copy tabs so the source and caret share the terminal's tab stops.
            for (index, part) in prefix.split('\t').enumerate() {
                if index > 0 {
                    out.write_char('\t')?;
                    column = next_tab_stop(column);
                }
                let width = part.width();
                write!(out, "{:width$}", "")?;
                column += width;
            }
            let mut end_column = column;
            for (index, part) in marked.split('\t').enumerate() {
                if index > 0 {
                    end_column = next_tab_stop(end_column);
                }
                end_column += part.width();
            }
            let caret_len = (end_column - column).max(1);
            if self.use_color {
                let c = if caret_char == '^' {
                    "\x1b[1;31m"
                } else {
                    "\x1b[1;34m"
                };
                out.write_str(c)?;
                for _ in 0..caret_len {
                    out.write_char(caret_char)?;
                }
                out.write_str("\x1b[0m")?;
            } else {
                for _ in 0..caret_len {
                    out.write_char(caret_char)?;
                }
            }
            if let Some(msg) = label
                && !msg.is_empty()
            {
                write!(out, " {msg}")?;
            }
            out.write_char('\n')?;
        }
        Ok(())
    }
}

fn next_tab_stop(column: usize) -> usize {
    const TAB_WIDTH: usize = 8;
    column + TAB_WIDTH - column % TAB_WIDTH
}

fn split_snippet<'a>(
    file: &dyn SourceFile,
    span: Span,
    line: u32,
    line_text: &'a str,
) -> (&'a str, &'a str) {
    let Some(&line_start) = file.line_starts().get(line.saturating_sub(1) as usize) else {
        return ("", "");
    };
    let line_start = line_start as usize;
    let mut start = (span.start as usize)
        .saturating_sub(line_start)
        .min(line_text.len());
    while !line_text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (span.end as usize)
        .saturating_sub(line_start)
        .clamp(start, line_text.len());
    while !line_text.is_char_boundary(end) {
        end -= 1;
    }
    (&line_text[..start], &line_text[start..end])
}

impl DiagnosticRenderer for RichDiagnosticRenderer {
    fn render(
        &self,
        diag: &Diagnostic,
        source_map: &dyn DynSourceMap,
        out: &mut dyn fmt::Write,
    ) -> fmt::Result {
        self.write_header(diag, out)?;
        self.write_snippet(diag.span, "-->", '^', None, source_map, out)?;
        for sec in &diag.secondary {
            self.write_snippet(
                sec.span,
                ":::",
                '-',
                sec.message.as_deref(),
                source_map,
                out,
            )?;
        }
        for note in &diag.notes {
            writeln!(out, "   = note: {note}")?;
        }
        Ok(())
    }
}

/// Converts an [`ExportError`] into a [`Diagnostic`], preserving path and span when available.
pub fn export_error_to_diagnostic(err: &ExportError) -> Diagnostic {
    let span = err.span().unwrap_or_else(Span::dummy);
    let msg = match err {
        ExportError::Bottom { path, message, .. } => format_path_message(path, message),
        _ => err.to_string(),
    };
    Diagnostic::error(span, msg)
}

/// Converts a [`BottomInfo`] at `path` into a [`Diagnostic`].
pub fn bottom_info_to_diagnostic(path: &str, info: &BottomInfo<'_>) -> Diagnostic {
    let mut full;
    let path = if let Some(relative) = info.relative_path {
        full = path.to_owned();
        rscue_core::diag::push_relative_path(&mut full, relative);
        &full
    } else {
        path
    };
    let message = if info.kind == rscue_core::BottomKind::NotAllowedField && !path.is_empty() {
        "field not allowed"
    } else {
        &info.message
    };
    let mut diag =
        Diagnostic::error(info.span, format_path_message(path, message)).with_value_path(path);
    for &span in info.related {
        diag = diag.with_secondary_span(span);
    }
    if let Some(code) = &info.code {
        diag = diag.with_code(code.as_ref().to_string());
    }
    diag
}

/// An empty choice has no single primary location. Its branches carry the
/// actual source spans. Keep the header separate from the field diagnostics.
pub(crate) const COMMAND_MESSAGE: &str = "CLI_MESSAGE";
const CHOICE_HEADER: &str = "EVAL_EMPTY_DISJUNCTION";

fn collect_failure(path: &str, info: &BottomInfo<'_>, errors: &mut Vec<Diagnostic>) {
    let Some(group) = info.group else {
        errors.push(bottom_info_to_diagnostic(path, info));
        return;
    };
    let mut scope = path.to_owned();
    rscue_core::diag::push_relative_path(&mut scope, &group.path);
    if group.disjunction {
        let heading = format!("{} errors in empty disjunction", group.causes.len());
        errors.push(
            Diagnostic::error(Span::dummy(), format_path_message(&scope, &heading))
                .with_code(CHOICE_HEADER)
                .with_value_path(&scope),
        );
    }
    let start = errors.len();
    for cause in &group.causes[..] {
        collect_failure(&scope, &cause.as_info(), errors);
    }
    // A choice has canonical message ordering. Independent failures
    // on the same field retain the declaration order of the validators.
    if group.disjunction {
        errors[start..].sort_by(|a, b| a.message.cmp(&b.message));
    }
}

fn format_path_message(path: &str, message: &str) -> String {
    if path.is_empty() {
        message.to_string()
    } else {
        format!("{path}: {message}")
    }
}

/// Collected validation errors separated into hard errors and incomplete-value errors.
#[derive(Clone, Debug, Default)]
pub struct CollectedValidation {
    pub hard_errors: Vec<Diagnostic>,
    pub incomplete_errors: Vec<Diagnostic>,
}

impl CollectedValidation {
    /// Keep independent field errors in path order within each document.
    /// An error in one field does not make other fields irrelevant.
    pub(crate) fn into_errors(mut self, concrete: bool, all: bool) -> Vec<Diagnostic> {
        if concrete {
            self.hard_errors.append(&mut self.incomplete_errors);
        }
        let mut errors = self.hard_errors;
        if errors.len() > 1 {
            errors.sort_by(|a, b| {
                a.value_path.cmp(&b.value_path).then_with(|| {
                    (a.code.as_deref() != Some(CHOICE_HEADER))
                        .cmp(&(b.code.as_deref() != Some(CHOICE_HEADER)))
                })
            });
            if !all {
                errors.dedup();
            }
        }
        errors
    }

    pub fn is_clean(&self) -> bool {
        self.hard_errors.is_empty() && self.incomplete_errors.is_empty()
    }

    pub fn has_hard_errors(&self) -> bool {
        !self.hard_errors.is_empty()
    }

    pub fn has_incomplete_errors(&self) -> bool {
        !self.incomplete_errors.is_empty()
    }
}

/// Walks an evaluated `ValueView` collecting hard bottom errors and incomplete-value diagnostics.
pub fn collect_value_diagnostics(
    root: &dyn ValueView,
    all_errors: bool,
) -> CollectedValidation {
    collect_at(root, all_errors, None, None)
}

pub(crate) fn collect_selection_diagnostics(
    value: &rscue_evaluator::EvaluatedValue,
) -> CollectedValidation {
    collect_at(value, true, value.selection(), value.shared_path())
}

fn collect_at(
    root: &dyn ValueView,
    all_errors: bool,
    selection: Option<(&str, Span)>,
    shared_path: Option<&str>,
) -> CollectedValidation {
    let mut out = CollectedValidation::default();
    let mut path = Vec::new();
    if let Some((prefix, _)) = selection {
        path.push(PathSeg::Prefix(prefix, shared_path.unwrap_or(prefix)));
    }
    let mut visited = std::collections::HashSet::new();
    collect_rec(root, true, all_errors, &mut path, &mut visited, &mut out);
    if let Some((_, span)) = selection {
        for issue in &mut out.incomplete_errors {
            if issue.span.is_dummy() {
                issue.span = span;
            }
        }
    }
    out
}

fn collect_rec<'a>(
    val: &'a dyn ValueView,
    in_exported_data: bool,
    all_errors: bool,
    path: &mut Vec<PathSeg<'a>>,
    visited: &mut std::collections::HashSet<(usize, bool)>,
    out: &mut CollectedValidation,
) {
    // A flat package can form a very deep DAG. Diagnostics run after
    // evaluation returns, on the caller's stack. Keep the fast path for
    // ordinary depths, including each scalar of a wide struct.
    let probe = path.len().is_multiple_of(32);
    let mut visit = || collect_node(val, in_exported_data, all_errors, path, visited, out);
    if probe {
        stacker::maybe_grow(512 * 1024, 8 * 1024 * 1024, visit);
    } else {
        visit();
    }
}

fn collect_node<'a>(
    val: &'a dyn ValueView,
    in_exported_data: bool,
    all_errors: bool,
    path: &mut Vec<PathSeg<'a>>,
    visited: &mut std::collections::HashSet<(usize, bool)>,
    out: &mut CollectedValidation,
) {
    if !all_errors && !out.hard_errors.is_empty() {
        return;
    }

    match val.kind() {
        ValueKind::Bottom => {
            if let Some(info) = val.bottom_info() {
                if info.kind.is_unresolved() {
                    if in_exported_data {
                        let p = format_segments(path);
                        out.incomplete_errors
                            .push(bottom_info_to_diagnostic(&p, &info));
                    }
                } else {
                    let p = format_segments_at(path, true);
                    if all_errors {
                        collect_failure(&p, &info, &mut out.hard_errors);
                    } else {
                        out.hard_errors.push(bottom_info_to_diagnostic(&p, &info));
                    }
                }
            } else {
                let p = format_segments(path);
                out.hard_errors
                    .push(Diagnostic::error(Span::dummy(), format_path_message(&p, "_|_")));
            }
        }
        ValueKind::Struct => {
            let ptr = (val as *const dyn ValueView).cast::<()>() as usize;
            if !visited.insert((ptr, in_exported_data)) {
                return;
            }
            if in_exported_data && let Some(info) = val.pending_fields() {
                out.incomplete_errors
                    .push(bottom_info_to_diagnostic(&format_segments(path), &info));
            }
            for i in 0..val.struct_len() {
                let Some((info, child)) = val.struct_field_ref(i) else {
                    continue;
                };
                let presence = info.presence();
                if presence == rscue_core::FieldPresence::Optional {
                    continue;
                }
                let exported = info.is_exported_data();
                let kind = info.label_kind;
                let label = match info {
                    std::borrow::Cow::Borrowed(field) => {
                        std::borrow::Cow::Borrowed(field.label.as_str())
                    }
                    std::borrow::Cow::Owned(field) => std::borrow::Cow::Owned(field.label),
                };
                path.push(PathSeg::Field(label, kind));
                if exported {
                    if presence == rscue_core::FieldPresence::Required {
                        if in_exported_data {
                            let p = format_segments(path);
                            let mut missing = Diagnostic::error(
                                val.incomplete_field_span(i).unwrap_or_else(Span::dummy),
                                format!("{p}: field is required but not present"),
                            )
                            .with_value_path(&p);
                            missing.secondary.extend(
                                val.input_origins()
                                    .iter()
                                    .copied()
                                    .map(rscue_core::SecondarySpan::bare),
                            );
                            out.incomplete_errors.push(missing);
                        }
                    } else {
                        let before = out.incomplete_errors.len();
                        collect_rec(child, in_exported_data, all_errors, path, visited, out);
                        if out.incomplete_errors.len() > before
                            && let Some(origin) = val.incomplete_field_span(i)
                        {
                            for issue in &mut out.incomplete_errors[before..] {
                                if issue.span.is_dummy() {
                                    issue.span = origin;
                                }
                            }
                        }
                    }
                } else {
                    // Definitions and hidden fields must still reject hard bottom errors,
                    // while allowing incomplete types/constraints.
                    collect_rec(child, false, all_errors, path, visited, out);
                }
                path.pop();
                if !all_errors && !out.hard_errors.is_empty() {
                    return;
                }
            }
        }
        ValueKind::List => {
            let ptr = (val as *const dyn ValueView).cast::<()>() as usize;
            if !visited.insert((ptr, in_exported_data)) {
                return;
            }
            // An ellipsis constrains future elements. Only the fixed prefix
            // needs to be concrete for export and vet -c.
            for i in 0..val.list_len() {
                if let Some(elem) = val.list_elem(i) {
                    path.push(PathSeg::Index(i));
                    collect_rec(elem, in_exported_data, all_errors, path, visited, out);
                    path.pop();
                    if !all_errors && !out.hard_errors.is_empty() {
                        return;
                    }
                }
            }
        }
        ValueKind::Disjunction => {
            if let Some(def) = val.default_view() {
                collect_rec(def, in_exported_data, all_errors, path, visited, out);
            } else if in_exported_data {
                let p = format_segments(path);
                let message = constraint_text(val)
                    .map(|v| format!("incomplete value {v}"))
                    .unwrap_or_else(|| {
                        "incomplete value: disjunction has no unique default".into()
                    });
                out.incomplete_errors.push(
                    Diagnostic::error(Span::dummy(), format_path_message(&p, &message))
                        .with_value_path(&p),
                );
            }
        }
        ValueKind::Top | ValueKind::Number | ValueKind::Bound | ValueKind::Validator => {
            if in_exported_data {
                let desc = match val.kind() {
                    ValueKind::Top => "_".to_string(),
                    ValueKind::Number => "number".to_string(),
                    ValueKind::Validator => val
                        .validator()
                        .map(|v| v.describe())
                        .unwrap_or_else(|| "validator".to_string()),
                    ValueKind::Bound => constraint_text(val).unwrap_or_else(|| "bound".into()),
                    _ => unreachable!(),
                };
                let p = format_segments(path);
                out.incomplete_errors.push(
                    Diagnostic::error(
                        Span::dummy(),
                        format_path_message(&p, &format!("incomplete value {desc}")),
                    )
                    .with_value_path(&p),
                );
            }
        }
        ValueKind::Bool if val.as_bool().is_none() => {
            push_incomplete_scalar(in_exported_data, path, "bool", out);
        }
        ValueKind::Int if val.as_int().is_none() => {
            push_incomplete_scalar(in_exported_data, path, "int", out);
        }
        ValueKind::Float if val.as_float().is_none() => {
            push_incomplete_scalar(in_exported_data, path, "float", out);
        }
        ValueKind::String if val.as_str().is_none() => {
            push_incomplete_scalar(in_exported_data, path, "string", out);
        }
        ValueKind::Bytes if val.as_bytes().is_none() => {
            push_incomplete_scalar(in_exported_data, path, "bytes", out);
        }
        _ => {}
    }
}

// Reuse the CUE writer for escaping, precision and operator precedence.
// Skip large or multiline values before expanding a whole shared DAG into
// a diagnostic. Concrete exports can visit many such constraints.
fn constraint_text(value: &dyn ValueView) -> Option<String> {
    use rscue_export::{CueExporter, CueOptions, Exporter, FmtFormatWriter};

    struct Line(String);
    impl fmt::Write for Line {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            if self.0.len() + text.len() > 1024 || text.contains('\n') {
                return Err(fmt::Error);
            }
            self.0.push_str(text);
            Ok(())
        }
    }
    let mut line = Line(String::new());
    CueExporter::new(CueOptions::eval().with_trailing_newline(false))
        .export_to(value, &mut FmtFormatWriter(&mut line))
        .ok()?;
    Some(line.0)
}

fn push_incomplete_scalar(
    in_exported_data: bool,
    path: &[PathSeg],
    ty_name: &str,
    out: &mut CollectedValidation,
) {
    if in_exported_data {
        let p = format_segments(path);
        out.incomplete_errors.push(
            Diagnostic::error(
                Span::dummy(),
                format_path_message(&p, &format!("incomplete value {ty_name}")),
            )
            .with_value_path(&p),
        );
    }
}

enum PathSeg<'a> {
    Prefix(&'a str, &'a str),
    Field(std::borrow::Cow<'a, str>, rscue_core::LabelKind),
    Index(usize),
}

fn format_segments(segs: &[PathSeg]) -> String {
    format_segments_at(segs, false)
}

fn format_segments_at(segs: &[PathSeg], conflict: bool) -> String {
    let mut out = String::new();
    for seg in segs {
        match seg {
            PathSeg::Prefix(path, origin) => out.push_str(if conflict { origin } else { path }),
            PathSeg::Field(name, kind) => rscue_core::diag::push_label(&mut out, name, *kind),
            PathSeg::Index(idx) => {
                use std::fmt::Write;
                if !out.is_empty() {
                    out.push('.');
                }
                let _ = write!(out, "{idx}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rscue_core::{
        BottomKind, DisjunctionVariant, FieldInfo, InMemorySourceMap, MaterializedList,
        MaterializedStruct, MaterializedValue, SourceMap,
    };

    #[test]
    fn rich_diagnostic_renderer_renders_line_col_utf8_and_secondary() {
        let mut sm = InMemorySourceMap::new();
        let src = "package demo\nname: \"héllo\"\ncount: 1 & 2\n";
        let fid = sm.add_file("demo.cue", src);

        let one_start = src.find('1').unwrap() as u32;
        let two_start = src.find('2').unwrap() as u32;

        let diag = Diagnostic::error(Span::new(fid, two_start, two_start + 1), "conflicting values 2 and 1")
            .with_code("E002")
            .with_secondary(Span::new(fid, one_start, one_start + 1), "first value here")
            .with_note("ints 1 and 2 cannot unify");

        let renderer = RichDiagnosticRenderer::new();
        let mut out = String::new();
        renderer.render(&diag, &sm, &mut out).unwrap();

        assert!(out.contains("error[E002]: conflicting values 2 and 1\n"));
        assert!(out.contains("--> demo.cue:3:12\n"));
        assert!(out.contains(" 3 | count: 1 & 2\n"));
        assert!(out.contains("   |            ^\n"));
        assert!(out.contains("::: demo.cue:3:8\n"));
        assert!(out.contains("   |        - first value here\n"));
        assert!(out.contains("   = note: ints 1 and 2 cannot unify\n"));

        // A multibyte character with display width one occupies one column
        let llo_start = src.find("llo").unwrap() as u32;
        let utf8_diag = Diagnostic::warning(Span::new(fid, llo_start, llo_start + 3), "check spelling");
        let mut out2 = String::new();
        renderer.render(&utf8_diag, &sm, &mut out2).unwrap();
        assert!(out2.contains("warning: check spelling\n"));
        assert!(out2.contains("--> demo.cue:2:10\n"));
        assert!(out2.contains(" 2 | name: \"héllo\"\n"));
        assert!(out2.contains("   |          ^^^\n"));

        // Dummy span renders cleanly without snippet
        let dummy_diag = Diagnostic::error(Span::dummy(), "missing package");
        let mut out3 = String::new();
        renderer.render(&dummy_diag, &sm, &mut out3).unwrap();
        assert_eq!(out3, "error: missing package\n");
    }

    #[test]
    fn diagnostic_carets_use_terminal_columns() {
        for (source, prefix, marked, column, carets) in [
            ("abc", "a", "bc", 2, " ^^"),
            ("a\tbc", "a\t", "b", 3, " \t^"),
            ("a\tbc", "a", "\tb", 2, " ^^^"),
            ("漢字x", "漢", "字", 2, "  ^^"),
            ("e\u{301}x", "e\u{301}", "x", 3, " ^"),
            ("xe\u{301}", "x", "e\u{301}", 2, " ^"),
        ] {
            let mut sm = InMemorySourceMap::new();
            let file = sm.add_file("sample.cue", source);
            let span = Span::new(
                file,
                prefix.len() as u32,
                (prefix.len() + marked.len()) as u32,
            );
            let mut out = String::new();
            RichDiagnosticRenderer::new()
                .render(&Diagnostic::error(span, "test"), &sm, &mut out)
                .unwrap();
            assert_eq!(
                out,
                format!(
                    "error: test\n  --> sample.cue:1:{column}\n   |\n 1 | {source}\n   | {carets}\n"
                )
            );
        }
    }

    #[test]
    fn incomplete_constraint_diagnostics_are_bounded_single_lines() {
        let choices = |left| {
            MaterializedValue::disjunction(vec![
                DisjunctionVariant {
                    is_default: false,
                    value: left,
                },
                DisjunctionVariant {
                    is_default: false,
                    value: MaterializedValue::String(None),
                },
            ])
        };
        let text = choices(MaterializedValue::string("one"));
        let errors = collect_value_diagnostics(&text, true);
        assert_eq!(
            errors.incomplete_errors[0].message,
            "incomplete value \"one\" | string"
        );
        let large = choices(MaterializedValue::string("x".repeat(20_000)));
        let errors = collect_value_diagnostics(&large, true);
        assert!(
            errors.incomplete_errors[0]
                .message
                .contains("no unique default")
        );
    }

    #[test]
    fn collect_value_diagnostics_separates_hard_and_incomplete() {
        let val = MaterializedValue::Struct(
            MaterializedStruct::new()
                .with_field("ok", MaterializedValue::int(1))
                .with_field("inc", MaterializedValue::String(None))
                .with_field(
                    "def_ok",
                    MaterializedValue::disjunction(vec![
                        DisjunctionVariant {
                            is_default: true,
                            value: MaterializedValue::string("prod"),
                        },
                        DisjunctionVariant {
                            is_default: false,
                            value: MaterializedValue::String(None),
                        },
                    ]),
                )
                .with_field_info(
                    FieldInfo::definition("#Schema"),
                    MaterializedValue::Struct(
                        MaterializedStruct::new()
                            .with_field("tmpl", MaterializedValue::Int(None))
                            .with_field("bad", MaterializedValue::bottom(BottomKind::Conflict, "conflict")),
                    ),
                )
                .with_field_info(
                    FieldInfo::regular("opt").optional(true),
                    MaterializedValue::bottom(BottomKind::Conflict, "ignored optional"),
                )
                .with_field(
                    "items",
                    MaterializedValue::List(MaterializedList::open(
                        vec![MaterializedValue::int(1)],
                        None,
                    )),
                ),
        );

        let collected = collect_value_diagnostics(&val, true);
        assert_eq!(collected.hard_errors.len(), 1);
        assert!(
            collected.hard_errors[0]
                .message
                .contains("#Schema.bad: conflict")
        );
        assert_eq!(collected.incomplete_errors.len(), 1);
        assert!(
            collected.incomplete_errors[0]
                .message
                .contains("inc: incomplete value string")
        );
    }
}
