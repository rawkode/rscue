//! Shared conversion of data schemas and CUE documents.
mod input;
mod output;

use super::mod_common::plain;
use crate::error::CliError;
pub(crate) use input::{convert, read_schema};
pub(super) use input::{crd, decode, import};
pub(super) use output::write;
use rscue_parser::format::{Options, format_source};
use serde_json::Value;

pub(super) fn label(name: &str) -> String {
    if name.starts_with(|ch: char| ch.is_alphabetic() || ch == '$')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        name.to_owned()
    } else {
        quoted(name)
    }
}

pub(super) fn quoted(text: &str) -> String {
    // JSON string escapes are also valid CUE escapes.
    serde_json::to_string(text).expect("serializing a string")
}

pub(super) fn format(text: &str) -> Result<String, CliError> {
    format_source(text, Options::default())
        .map_err(|d| plain(format!("cannot format CUE: {}", d[0].message)))
}

/// Use shorthand only in a field value, never in a list element.
pub(super) fn literal(value: &Value, shorthand: bool) -> String {
    match value {
        Value::Object(obj) if obj.is_empty() => "{}".into(),
        Value::Object(obj) => {
            let items = obj
                .iter()
                .map(|(name, child)| format!("{}: {}", label(name), literal(child, true)))
                .collect::<Vec<_>>();
            if shorthand && items.len() == 1 {
                items.into_iter().next().unwrap()
            } else {
                format!("{{\n{}\n}}", items.join("\n"))
            }
        }
        Value::Array(list) => {
            let items = list.iter().map(|v| literal(v, false)).collect::<Vec<_>>();
            format!("[{}]", items.join(", "))
        }
        other => other.to_string(),
    }
}

pub(super) fn data_body(value: &Value) -> String {
    if let Value::Object(obj) = value
        && !obj.is_empty()
    {
        obj.iter()
            .map(|(name, child)| format!("{}: {}", label(name), literal(child, true)))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        literal(value, false)
    }
}

fn definition(name: &str, declaration: bool) -> String {
    if name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        format!("#{name}")
    } else if declaration {
        format!("#Definitions: {}", quoted(name))
    } else {
        format!("#Definitions[{}]", quoted(name))
    }
}
