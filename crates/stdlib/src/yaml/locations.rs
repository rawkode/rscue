//! Source positions for YAML documents and aliases.
use super::{MaterializedValue, ValidatorError, YamlParser};
use crate::{SourceLocations, locations::Locations};

/// Decode one YAML document and preserve the byte positions of its fields.
pub fn unmarshal_yaml_with_locations(
    src: &str,
) -> Result<(MaterializedValue, SourceLocations), ValidatorError> {
    let mut parser = YamlParser::new(src, Locations::default());
    let value = super::single_document(parser.parse_stream()?)?;
    Ok((value, parser.records.documents.pop().unwrap_or_default()))
}

/// Returns a table of CUE diagnostic paths for each document in a YAML stream.
/// Only explicit occurrences are recorded. An alias points to its own use site.
pub fn source_locations(src: &str) -> Result<Vec<SourceLocations>, ValidatorError> {
    let mut parser = YamlParser::new(src, Locations::default());
    parser.parse_stream()?;
    Ok(parser.records.documents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_offsets_include_indentation_and_document_separators() {
        let text = "α: 42\r\n---\nitems:\n  - a: hello\n  - {a: false, other: [0, 2]}\nt: true\n";
        let docs = source_locations(text).unwrap();
        assert_eq!(docs.len(), 2);
        for (doc, path, value) in [
            (0, "α", "42"),
            (1, "items.0.a", "hello"),
            (1, "items.1.a", "false"),
            (1, "items.1.other.1", "2"),
            (1, "t", "true"),
        ] {
            let location = docs[doc][path];
            assert!(
                text[location.value..].starts_with(value),
                "{path} {location:?}"
            );
        }
    }

    #[test]
    fn flow_maps_keep_quoted_and_nested_labels_separate() {
        let input = r#"{"a.b":false, "a":{"b": 3}, "list": [1,2]}"#;
        let docs = source_locations(input).unwrap();
        let quoted = docs[0][r#""a.b""#];
        assert_eq!(quoted.key, 1);
        assert_eq!(quoted.value, 7);
        assert_eq!(docs[0]["a.b"].value, input.find('3').unwrap());
        assert_eq!(docs[0]["list.1"].value, input.rfind('2').unwrap());
    }
}
