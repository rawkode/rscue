//! Short, source-aware diagnostics for concrete values that cannot be
//! written using the selected encoding.
use rscue_core::{
    Diagnostic, FileId, InMemorySourceMap, SourceFile, Span, ValueKind, VecDiagnosticSink,
};
use rscue_evaluator::EvaluatedValue;
use rscue_export::{CueExporter, CueOptions, ExportError, Exporter, FormatWriter};
use rscue_parser::{LexerConfig, TokenKind, tokenize_all};

use crate::diag::COMMAND_MESSAGE;

/// Stop the exporter at the sink. Truncating after encoding could
/// materialize a very large shared value just to report a type error.
#[derive(Default)]
struct Preview(String);

impl FormatWriter for Preview {
    fn write_str(&mut self, s: &str) -> Result<(), ExportError> {
        if self.0.len() + s.len() > 512 {
            return Err(ExportError::Io("preview too long".into()));
        }
        self.0.push_str(s);
        Ok(())
    }
}

fn describe(value: &EvaluatedValue) -> Option<String> {
    let mut text = Preview::default();
    CueExporter::new(CueOptions::eval().with_top_level_braces(true))
        .export_to(value, &mut text)
        .ok()?;
    let mut diags = VecDiagnosticSink::new();
    let tokens = tokenize_all(FileId::new(0), &text.0, LexerConfig::default(), &mut diags);
    let mut result = String::new();
    let mut comma = false;
    for token in tokens {
        match token.kind {
            TokenKind::Comma => {
                comma = true;
                continue;
            }
            TokenKind::Eof => break,
            TokenKind::RBracket | TokenKind::RBrace => comma = false,
            _ => {}
        }
        if comma {
            result.push(',');
        }
        result.push_str(token.slice);
        comma = false;
    }
    Some(result)
}

pub(super) fn invalid_type(
    value: &EvaluatedValue,
    kind: ValueKind,
    expected: &str,
    map: &InMemorySourceMap,
) -> Diagnostic {
    let (path, mut span) = value.selection().unwrap_or(("", Span::dummy()));
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}: ")
    };
    let rendered = describe(value).unwrap_or_else(|| "...".to_owned());
    let name = format!("{kind:?}").to_ascii_lowercase();
    let msg = format!("{prefix}cannot use value {rendered} (type {name}) as {expected}");
    // A collection can combine many independent source expressions.
    if matches!(kind, ValueKind::List | ValueKind::Struct) {
        span = Span::dummy();
    } else if span.is_dummy()
        && let [file] = map.files()
    {
        let raw = file.source();
        if raw.trim() == rendered {
            let start = (raw.len() - raw.trim_start().len()) as u32;
            span = Span::new(file.id(), start, start + rendered.len() as u32);
        }
    }
    let diag = Diagnostic::error(span, msg);
    if span.is_dummy() {
        diag.with_code(COMMAND_MESSAGE)
    } else {
        diag
    }
}
