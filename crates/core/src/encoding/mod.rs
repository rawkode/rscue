//! Shared lexical primitives for stdlib and streaming exporters.

mod json;
mod yaml;

pub use json::{JsonEscaping, write_json_escaped};
pub use yaml::{YamlScalarStyle, write_yaml_quoted, yaml_needs_quotes};

/// Start offsets of a field's key and value in the original UTF-8 input.
/// The key of a list element or document root is the value itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataLocation {
    pub key: usize,
    pub value: usize,
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

fn hex_byte(byte: u8) -> [u8; 2] {
    [
        HEX_LOWER[(byte >> 4) as usize],
        HEX_LOWER[(byte & 0x0f) as usize],
    ]
}
