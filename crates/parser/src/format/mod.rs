//! Source formatting using syntax spans for operator roles and the original token
//! stream for comments, literal spelling and the author's paragraph boundaries.
mod layout;
mod render;

use rscue_core::{Diagnostic, FileId, Severity, VecDiagnosticSink};

use crate::{LexerConfig, parse_file, tokenize_all};
use layout::Layout;

/// Options that affect CUE source formatting.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Drop unnecessary quoting of ordinary string labels.
    pub simplify: bool,
    /// Use the formatv2 alignment rules.
    pub align: bool,
    /// Omit commas between list elements on separate lines.
    pub remove_list_commas: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            simplify: false,
            align: true,
            remove_list_commas: false,
        }
    }
}

/// Format a complete CUE file. Parse errors never produce partial formatted text.
pub fn format_source(src: &str, options: Options) -> Result<String, Vec<Diagnostic>> {
    format_file(src, options, false)
}

/// Render declarations on one line with explicit separators. Comments are
/// omitted. Literal contents, including embedded line breaks, are preserved.
pub fn compact_source(src: &str) -> Result<String, Vec<Diagnostic>> {
    format_file(src, Options::default(), true)
}

fn format_file(src: &str, options: Options, compact: bool) -> Result<String, Vec<Diagnostic>> {
    let id = FileId::new(0);
    let mut diags = VecDiagnosticSink::new();
    let (file, arena) = parse_file(id, src, &mut diags);
    if diags
        .diagnostics()
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return Err(diags.diagnostics().to_vec());
    }
    let tokens = tokenize_all(
        id,
        src,
        LexerConfig {
            scan_comments: !compact,
            insert_commas: compact,
        },
        &mut diags,
    );
    let layout = Layout::new(src, &file, &arena, options);
    let result = render::format(src, &tokens, &layout, options, compact);
    // Do not return invalid source if the layout printer encounters unfamiliar syntax.
    if result != src {
        let _ = parse_file(id, &result, &mut diags);
    }
    if diags
        .diagnostics()
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return Err(diags.diagnostics().to_vec());
    }
    Ok(result)
}
