//! Display of parser errors in CUE source and module files.
use crate::module::{go_is_print, go_quote};
use rscue_core::Diagnostic;
use std::fmt::Write as _;

/// Map internal token names to CUE scanner names and include the original spelling.
pub fn describe(source: &str, diag: &Diagnostic) -> (usize, String) {
    let mut offset = diag.span.start as usize;
    let message = if let Some((expectation, found)) = diag.message.split_once(", found '<")
        && let Some((token, _)) = found.split_once(">'")
    {
        let token = match token {
            "ident" => "IDENT",
            "int" => "INT",
            "float" => "FLOAT",
            "eof" => "EOF",
            "string" | "bytes" => "STRING",
            other => other,
        };
        if token == "EOF" {
            offset = source.len();
        }
        let literal = source
            .get(diag.span.start as usize..diag.span.end as usize)
            .unwrap_or_default();
        let suffix = if literal.is_empty() {
            String::new()
        } else {
            format!(" {literal}")
        };
        format!("{expectation}, found '{token}'{suffix}")
    } else if diag.message.starts_with("illegal character '")
        && let Some(ch) = source.get(offset..).unwrap_or_default().chars().next()
    {
        let mut message = format!("illegal character U+{:04X}", u32::from(ch));
        if go_is_print(ch) {
            let _ = write!(message, " {}", go_quote(&ch.to_string(), '\''));
        }
        message
    } else {
        diag.message.clone()
    };

    (offset, message)
}

/// One-based line and byte column. A trailing newline stays on the last line at EOF.
pub fn line_column(source: &str, offset: usize) -> (usize, usize) {
    let end = if offset == source.len() && source.ends_with('\n') {
        source.len() - 1
    } else {
        offset.min(source.len())
    };
    let before = &source.as_bytes()[..end];
    let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1;
    let column = offset
        - before
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |pos| pos + 1)
        + 1;
    (line, column)
}
