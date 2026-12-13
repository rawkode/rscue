//! TOML data conversions shared with the CLI.
use crate::helpers::require_bytes_or_str;
use crate::traits::{DefaultStdlibPackage, StdlibPackage};
use rscue_core::{BottomKind, MaterializedValue as Value, ValidatorError};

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
