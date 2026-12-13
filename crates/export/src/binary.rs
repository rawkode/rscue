//! Verbatim output for byte slices and UTF-8 string contents.
use crate::common::{bottom_error, incomplete_error, resolve_concrete_view};
use crate::{BinaryOptions, ExportError, ExportFormat, Exporter, FormatWriter};
use rscue_core::{ValueKind, ValueView};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BinaryExporter;

impl Exporter for BinaryExporter {
    type Options = BinaryOptions;

    fn options(&self) -> &Self::Options {
        &BinaryOptions
    }

    fn export_to<V: ValueView + ?Sized, W: FormatWriter + ?Sized>(
        &self,
        value: &V,
        writer: &mut W,
    ) -> Result<(), ExportError> {
        match value.kind() {
            ValueKind::String => writer.write_str(
                value
                    .as_str()
                    .ok_or_else(|| incomplete_error(value, None))?,
            ),
            ValueKind::Bytes => writer.write_bytes_raw(
                value
                    .as_bytes()
                    .ok_or_else(|| incomplete_error(value, None))?,
            ),
            ValueKind::Bottom => Err(bottom_error(value, None)),
            ValueKind::Disjunction => {
                let default =
                    value
                        .default_view()
                        .ok_or_else(|| ExportError::AmbiguousDisjunction {
                            path: String::new(),
                        })?;
                self.export_to(resolve_concrete_view(default, None)?, writer)
            }
            kind => Err(ExportError::UnsupportedValue {
                format: ExportFormat::Binary,
                path: String::new(),
                kind,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rscue_core::MaterializedValue;

    #[test]
    fn binary_preserves_non_utf8_and_zero_bytes() {
        let bytes = vec![0xff, 0, 10, 0xdd];
        let v = MaterializedValue::Bytes(Some(bytes.clone()));
        assert_eq!(BinaryExporter.export_to_vec(&v).unwrap(), bytes);
        assert!(BinaryExporter.export_to_string(&v).is_err());
        let text = MaterializedValue::String(Some("some text".into()));
        assert_eq!(BinaryExporter.export_to_vec(&text).unwrap(), b"some text");
    }
}
