//! Diagnostic types and sink traits for reporting errors, warnings, and notes.

use std::borrow::Cow;
use std::fmt;

use crate::span::{Span, Spanned};

/// Diagnostic severity level.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error => f.write_str("error"),
            Self::Warning => f.write_str("warning"),
            Self::Note => f.write_str("note"),
        }
    }
}

/// Additional labeled source location attached to a [`Diagnostic`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SecondarySpan {
    pub span: Span,
    pub message: Option<String>,
}

impl SecondarySpan {
    /// Creates a secondary span with an explanatory label.
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: Some(message.into()),
        }
    }

    /// Creates a secondary span without an explanatory label.
    pub fn bare(span: Span) -> Self {
        Self {
            span,
            message: None,
        }
    }
}

/// Structured compiler/evaluator diagnostic with primary and secondary spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// CUE value path for a diagnostic produced by validation, if available.
    /// Kept separate so consumers need not parse the formatted message.
    pub value_path: Option<Box<str>>,
    pub code: Option<Cow<'static, str>>,
    pub span: Span,
    pub message: String,
    pub secondary: Vec<SecondarySpan>,
    pub notes: Vec<String>,
}

impl Diagnostic {
    /// Constructs a new [`Diagnostic`] with the given severity, primary span, and message.
    pub fn new(severity: Severity, span: Span, message: impl Into<String>) -> Self {
        Self {
            severity,
            value_path: None,
            code: None,
            span,
            message: message.into(),
            secondary: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// Attach a value path to a validation diagnostic.
    pub fn with_value_path(mut self, path: &str) -> Self {
        self.value_path = Some(path.into());
        self
    }

    /// Shorthand for an error diagnostic.
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, span, message)
    }

    /// Shorthand for a warning diagnostic.
    pub fn warning(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, span, message)
    }

    /// Shorthand for a note diagnostic.
    pub fn note(span: Span, message: impl Into<String>) -> Self {
        Self::new(Severity::Note, span, message)
    }

    /// Attaches a diagnostic code (e.g. `"E0001"`).
    pub fn with_code(mut self, code: impl Into<Cow<'static, str>>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// Attaches a labeled secondary span.
    pub fn with_secondary(mut self, span: Span, message: impl Into<String>) -> Self {
        self.secondary.push(SecondarySpan::new(span, message));
        self
    }

    /// Attaches an unlabeled secondary span.
    pub fn with_secondary_span(mut self, span: Span) -> Self {
        self.secondary.push(SecondarySpan::bare(span));
        self
    }

    /// Attaches a trailing note.
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Returns the primary span if it is not a dummy span.
    #[inline]
    pub fn primary_span(&self) -> Option<Span> {
        (!self.span.is_dummy()).then_some(self.span)
    }
}

impl Spanned for Diagnostic {
    #[inline]
    fn span(&self) -> Span {
        self.span
    }
}

/// Sink accepting diagnostics emitted during lexing, parsing, loading, or evaluation.
///
/// Object-safe for `&mut dyn DiagnosticSink` at cold boundaries while supporting
/// static dispatch `<D: DiagnosticSink>` on hot paths.
pub trait DiagnosticSink {
    /// Emits a structured diagnostic into the sink.
    fn emit(&mut self, diag: Diagnostic);
    /// Returns `true` if at least one error diagnostic has been emitted.
    fn has_errors(&self) -> bool;
    /// Returns the number of error diagnostics recorded.
    fn error_count(&self) -> usize;
    /// Returns the number of warning diagnostics recorded.
    fn warning_count(&self) -> usize;

    /// Convenience helper to emit an error diagnostic.
    #[inline]
    fn error(&mut self, span: Span, message: impl Into<String>)
    where
        Self: Sized,
    {
        self.emit(Diagnostic::error(span, message));
    }

    /// Convenience helper to emit a warning diagnostic.
    #[inline]
    fn warning(&mut self, span: Span, message: impl Into<String>)
    where
        Self: Sized,
    {
        self.emit(Diagnostic::warning(span, message));
    }

    /// Convenience helper to emit a note diagnostic.
    #[inline]
    fn note(&mut self, span: Span, message: impl Into<String>)
    where
        Self: Sized,
    {
        self.emit(Diagnostic::note(span, message));
    }
}

impl<S: DiagnosticSink + ?Sized> DiagnosticSink for &mut S {
    #[inline]
    fn emit(&mut self, diag: Diagnostic) {
        (**self).emit(diag);
    }

    #[inline]
    fn has_errors(&self) -> bool {
        (**self).has_errors()
    }

    #[inline]
    fn error_count(&self) -> usize {
        (**self).error_count()
    }

    #[inline]
    fn warning_count(&self) -> usize {
        (**self).warning_count()
    }
}

/// Default [`DiagnosticSink`] storing all diagnostics in a `Vec`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VecDiagnosticSink {
    diagnostics: Vec<Diagnostic>,
    error_count: usize,
    warning_count: usize,
}

impl VecDiagnosticSink {
    /// Creates an empty [`VecDiagnosticSink`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns all recorded diagnostics in emission order.
    #[inline]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Consumes the sink and returns the collected diagnostics.
    #[inline]
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    /// Drains all collected diagnostics and resets error/warning counts.
    pub fn take(&mut self) -> Vec<Diagnostic> {
        self.error_count = 0;
        self.warning_count = 0;
        std::mem::take(&mut self.diagnostics)
    }

    /// Clears all recorded diagnostics and counts.
    pub fn clear(&mut self) {
        self.diagnostics.clear();
        self.error_count = 0;
        self.warning_count = 0;
    }

    /// Appends multiple diagnostics from an iterator.
    pub fn extend(&mut self, iter: impl IntoIterator<Item = Diagnostic>) {
        for diag in iter {
            self.emit(diag);
        }
    }
}

impl DiagnosticSink for VecDiagnosticSink {
    #[inline]
    fn emit(&mut self, diag: Diagnostic) {
        match diag.severity {
            Severity::Error => self.error_count += 1,
            Severity::Warning => self.warning_count += 1,
            Severity::Note => {}
        }
        self.diagnostics.push(diag);
    }

    #[inline]
    fn has_errors(&self) -> bool {
        self.error_count > 0
    }

    #[inline]
    fn error_count(&self) -> usize {
        self.error_count
    }

    #[inline]
    fn warning_count(&self) -> usize {
        self.warning_count
    }
}

/// Append a regular string field. Strings such as `"#v"` and `"_x"` are
/// data fields even though their unquoted names have a different meaning.
pub fn push_field(path: &mut String, name: &str) {
    push_label(path, name, crate::LabelKind::Regular);
}

/// Append a label, preserving definitions and hidden identifiers in paths.
pub fn push_label(path: &mut String, name: &str, kind: crate::LabelKind) {
    if !path.is_empty() {
        path.push('.');
    }
    if kind.is_hidden() || kind.is_definition() || is_unquoted_field(name) {
        path.push_str(name);
        return;
    }
    path.push('"');
    for ch in name.chars() {
        match ch {
            '"' => path.push_str("\\\""),
            '\\' => path.push_str("\\\\"),
            '\n' => path.push_str("\\n"),
            '\r' => path.push_str("\\r"),
            '\t' => path.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(path, "\\u{:04x}", c as u32);
            }
            c => path.push(c),
        }
    }
    path.push('"');
}

/// Join an already formatted relative diagnostic path to its containing value.
pub fn push_relative_path(path: &mut String, relative: &str) {
    if !path.is_empty() && !relative.is_empty() && !relative.starts_with('[') {
        path.push('.');
    }
    path.push_str(relative);
}

/// Whether a data key can be written as an identifier without changing its kind.
#[inline]
pub fn is_unquoted_field(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start = first.is_alphabetic() || first == '$';
    valid_start && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::FileId;

    #[test]
    fn regular_keys_remain_distinct_from_hidden_fields_and_definitions() {
        use crate::LabelKind;
        let mut path = String::new();
        push_label(&mut path, "#schema", LabelKind::Definition);
        push_label(&mut path, "_secret", LabelKind::Hidden);
        push_label(&mut path, "_#inner", LabelKind::HiddenDefinition);
        for key in ["#schema", "_secret", "_#inner", "a.b", "α", "$v"] {
            push_field(&mut path, key);
        }
        assert_eq!(
            path,
            r##"#schema._secret._#inner."#schema"."_secret"."_#inner"."a.b".α.$v"##
        );
    }

    #[test]
    fn diagnostic_sink_tracks_counts_and_spans() {
        let mut sink = VecDiagnosticSink::new();
        assert!(!sink.has_errors());

        let f = FileId::new(0);
        let d1 = Diagnostic::error(Span::new(f, 0, 5), "conflicting values")
            .with_code("E001")
            .with_secondary(Span::new(f, 10, 15), "first defined here")
            .with_note("expected string, found int");
        sink.emit(d1);
        sink.warning(Span::new(f, 20, 22), "unused alias");
        sink.note(Span::dummy(), "context note");

        assert!(sink.has_errors());
        assert_eq!(sink.error_count(), 1);
        assert_eq!(sink.warning_count(), 1);
        assert_eq!(sink.diagnostics().len(), 3);
        assert_eq!(sink.diagnostics()[0].code.as_deref(), Some("E001"));
        assert_eq!(sink.diagnostics()[0].primary_span(), Some(Span::new(f, 0, 5)));
        assert_eq!(sink.diagnostics()[2].primary_span(), None);

        // Object-safe sink dispatch
        let dyn_sink: &mut dyn DiagnosticSink = &mut sink;
        dyn_sink.emit(Diagnostic::error(Span::dummy(), "second error"));
        assert_eq!(sink.error_count(), 2);

        let drained = sink.take();
        assert_eq!(drained.len(), 4);
        assert!(!sink.has_errors());
        assert!(sink.diagnostics().is_empty());
    }
}
