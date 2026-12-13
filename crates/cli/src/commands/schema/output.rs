//! Encode the shared schema representation as a CLI document.
use rscue_export::schema::{SchemaFormat, SchemaSource, generate};
use serde::Serialize;

use super::super::sources::Sources;
use super::{CliError, data_body, format, plain};

pub(in crate::commands) fn encode(
    sources: &Sources,
    root: usize,
    selector: Option<&str>,
    encoding: &str,
) -> Result<String, CliError> {
    let schema_format = if encoding.starts_with("openapi") {
        SchemaFormat::OpenApi {
            version: "3.0.0",
            info: None,
            expand_references: false,
        }
    } else {
        SchemaFormat::JsonSchema { selector }
    };
    let inputs = sources.graph.packages[root]
        .files
        .iter()
        .map(|file| SchemaSource::file(file.file_id, sources.text(file.file_id)));
    let result = generate(inputs, schema_format).map_err(plain)?;
    match encoding.split_once('+').map_or("json", |(_, ext)| ext) {
        "cue" => format(&data_body(&result)),
        "json" => {
            let mut bytes = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
            result
                .serialize(&mut serde_json::Serializer::with_formatter(
                    &mut bytes, formatter,
                ))
                .map_err(plain)?;
            bytes.push(b'\n');
            String::from_utf8(bytes).map_err(plain)
        }
        "yaml" | "yml" => {
            let data = rscue_stdlib::json_fmt::unmarshal_json(result.to_string().as_bytes())
                .map_err(plain)?;
            Ok(rscue_export::export_yaml(&data)?)
        }
        ext => Err(plain(format!("unknown schema encoding {ext:?}"))),
    }
}
