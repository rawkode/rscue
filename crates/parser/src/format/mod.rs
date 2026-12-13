//! Source formatting using syntax spans for operator roles and the original token
//! stream for comments, literal spelling and the author's paragraph boundaries.
mod labels;
mod layout;
mod render;
mod structure;

use rscue_core::{Diagnostic, FileId, Severity, VecDiagnosticSink};

use crate::{AstArena, File, LexerConfig, parse_file, tokenize_all};
use layout::Layout;

/// Options that affect CUE source formatting.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Shorten unambiguous labels, singleton fields and open patterns.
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

fn parse_checked(
    src: &str,
    diags: &mut VecDiagnosticSink,
) -> Result<(File, AstArena), Vec<Diagnostic>> {
    let result = parse_file(FileId::new(0), src, diags);
    if diags
        .diagnostics()
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        Err(diags.diagnostics().to_vec())
    } else {
        Ok(result)
    }
}

// Moving a marker can also move its comments. Check their text independently
// of order. A lost newline can turn the next field into a valid line comment.
fn comments<'a>(src: &'a str, file: &File, arena: &AstArena) -> Vec<&'a str> {
    let mut texts: Vec<_> = arena
        .comments(file.comments)
        .iter()
        .map(|c| src[c.span.start as usize..c.span.end as usize].trim_end())
        .collect();
    texts.sort_unstable();
    texts
}

fn format_file(input: &str, options: Options, compact: bool) -> Result<String, Vec<Diagnostic>> {
    let mut diags = VecDiagnosticSink::new();
    let (mut file, mut arena) = parse_checked(input, &mut diags)?;
    let mut original_comments = Vec::new();
    let mut src = input;
    let rewritten;
    if !compact {
        original_comments = comments(input, &file, &arena);
        rewritten = structure::rewrite(input, &file, &arena, options.simplify);
        if let Some(text) = rewritten.as_deref().filter(|s| *s != input) {
            src = text;
            (file, arena) = parse_checked(src, &mut diags)?;
        }
    }
    let tokens = tokenize_all(
        file.file_id,
        src,
        LexerConfig {
            scan_comments: !compact,
            insert_commas: compact,
        },
        &mut diags,
    );
    let mut layout = Layout::new(src, &file, &arena, options);
    if !compact && !layout.interpolation.is_empty() {
        render::interpolations(src, &tokens, &arena, &mut layout);
    }
    let result = render::format(src, &tokens, &layout, options, compact);
    if result != input {
        let (final_file, final_arena) = parse_checked(&result, &mut diags)?;
        if !compact && original_comments != comments(&result, &final_file, &final_arena) {
            return Err(vec![Diagnostic::error(
                file.span,
                "formatting would change a source comment",
            )]);
        }
    }
    Ok(result)
}
