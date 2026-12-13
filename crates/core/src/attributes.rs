//! Shared CUE attribute argument handling for evaluators and encoders.

/// Splits a CUE attribute body at top-level commas outside strings and delimiters.
pub fn split_attribute_arguments(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'#' | b'"' | b'\'' => {
                index = end_of_cue_string(body, index);
            }
            b'[' | b'{' | b'(' => {
                depth += 1;
            }
            b']' | b'}' | b')' => {
                depth = depth.saturating_sub(1);
            }
            b',' if depth == 0 => {
                args.push(&body[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    args.push(&body[start..]);
    args
}

fn end_of_cue_string(body: &str, start: usize) -> usize {
    let bytes = body.as_bytes();
    let mut hashes = 0usize;
    while start + hashes < bytes.len() && bytes[start + hashes] == b'#' {
        hashes += 1;
    }
    let open = start + hashes;
    if open >= bytes.len() || (bytes[open] != b'"' && bytes[open] != b'\'') {
        return start;
    }
    let quote = bytes[open] as char;
    let closing = format!("{quote}{}", "#".repeat(hashes));
    let mut pos = open + 1;
    while pos < bytes.len() {
        if hashes == 0 && bytes[pos] == b'\\' {
            pos += 2;
            continue;
        }
        if bytes[pos..].starts_with(closing.as_bytes()) {
            return pos + closing.len() - 1;
        }
        pos += 1;
    }
    bytes.len().saturating_sub(1)
}

/// Decodes a CUE string argument and preserves unquoted attribute text.
pub fn unquote_attribute_value(value: &str) -> String {
    crate::literal::unquote_string(value).unwrap_or_else(|_| value.to_owned())
}
