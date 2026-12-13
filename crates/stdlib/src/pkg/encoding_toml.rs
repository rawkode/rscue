//! TOML data conversions shared with the CLI.
use crate::SourceLocations;
use crate::helpers::require_bytes_or_str;
use crate::traits::{DefaultStdlibPackage, StdlibPackage};
use rscue_core::encoding::DataLocation;
use rscue_core::{BottomKind, MaterializedValue as Value, ValidatorError};
use serde::Deserialize;
use std::fmt::Write as _;
use toml::de::{DeTable, DeValue};

pub fn build_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("encoding/toml")
        .with_fn("Marshal", 1, 1, |args| {
            rscue_export::export_toml(args[0])
                .map(Value::string)
                .map_err(|err| {
                    if err.is_incomplete() {
                        ValidatorError::incomplete(err.to_string())
                    } else {
                        invalid(err)
                    }
                })
        })
        .with_fn("Unmarshal", 1, 1, |args| {
            unmarshal(require_bytes_or_str(args[0], "toml.Unmarshal")?)
        })
}

fn invalid(err: impl std::fmt::Display) -> ValidatorError {
    ValidatorError::new(BottomKind::EvalError, err.to_string())
}

/// Decode a TOML document, preserving the order of its table entries.
pub fn unmarshal(bytes: &[u8]) -> Result<Value, ValidatorError> {
    let text = std::str::from_utf8(bytes).map_err(invalid)?;
    let table: toml::Table = toml::from_str(text).map_err(invalid)?;
    toml_value(toml::Value::Table(table))
}

fn toml_value(v: toml::Value) -> Result<Value, ValidatorError> {
    Ok(match v {
        toml::Value::Table(table) => {
            let mut m = rscue_core::MaterializedStruct::new();
            for (key, value) in table {
                m = m.with_field(key, toml_value(value)?);
            }
            Value::Struct(m)
        }
        toml::Value::Array(array) => Value::List(rscue_core::MaterializedList::closed(
            array
                .into_iter()
                .map(toml_value)
                .collect::<Result<_, _>>()?,
        )),
        toml::Value::String(s) => Value::string(s),
        toml::Value::Datetime(d) => Value::string(d.to_string()),
        toml::Value::Integer(i) => Value::int(i),
        toml::Value::Boolean(b) => Value::bool(b),
        toml::Value::Float(f) if f.is_finite() => {
            crate::helpers::f64_to_cue_value(f, "toml.Unmarshal")?
        }
        toml::Value::Float(_) => return Err(invalid("cannot import a non-finite TOML float")),
    })
}

/// Find original byte positions in a TOML document, including arrays of tables.
pub fn source_locations(text: &str) -> Result<SourceLocations, ValidatorError> {
    let table = DeTable::parse(text).map_err(invalid)?;
    Ok(locations(table.get_ref()))
}

/// Read a TOML file and collect offsets before consuming the parsed table.
pub fn unmarshal_with_locations(text: &str) -> Result<(Value, SourceLocations), ValidatorError> {
    let table = DeTable::parse(text).map_err(invalid)?;
    let positions = locations(table.get_ref());
    let table = toml::Table::deserialize(toml::de::Deserializer::from(table)).map_err(invalid)?;
    Ok((toml_value(toml::Value::Table(table))?, positions))
}

fn locations(table: &DeTable<'_>) -> SourceLocations {
    let mut out = SourceLocations::default();
    if let Some(key) = table.keys().next() {
        let first = key.span().start;
        out.insert(
            String::new(),
            DataLocation {
                key: first,
                value: first,
            },
        );
    }
    table_locations(table, &mut String::new(), &mut out);
    out
}

fn table_locations(table: &DeTable<'_>, path: &mut String, out: &mut SourceLocations) {
    let parent = path.len();
    for (key, value) in table {
        rscue_core::diag::push_field(path, key.get_ref());
        record_location(value, Some(key.span().start), path, out);
        path.truncate(parent);
    }
}

fn record_location(
    value: &toml::Spanned<DeValue<'_>>,
    key: Option<usize>,
    path: &mut String,
    out: &mut SourceLocations,
) {
    let mut start = value.span().start;
    // A dotted key contributes a nested struct beginning at the next
    // segment. An inline table already has an explicit opening brace.
    if let DeValue::Table(table) = value.get_ref()
        && let Some(key) = key
        && start == key
        && let Some(child) = table.keys().next()
        && child.span().start > key
    {
        start = child.span().start;
    }
    out.insert(
        path.clone(),
        DataLocation {
            key: key.unwrap_or(start),
            value: start,
        },
    );
    match value.get_ref() {
        DeValue::Table(table) => table_locations(table, path, out),
        DeValue::Array(elements) => {
            let parent = path.len();
            for (i, elem) in elements.iter().enumerate() {
                let _ = write!(path, ".{i}");
                record_location(elem, None, path, out);
                path.truncate(parent);
            }
        }
        _ => {}
    }
}
