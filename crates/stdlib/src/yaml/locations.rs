//! Optional source mapping for already validated JSON/YAML input. The normal
//! decoder is instantiated with a zero-sized recorder and retains no paths.
use std::collections::HashMap;
use std::fmt::Write;

use super::{ValidatorError, YamlParser};
use rscue_core::diag::push_field;

/// Start offsets of a field's key and value in the original UTF-8 input.
/// The key of a list element or document root is the value itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub key: usize,
    pub value: usize,
}

/// Returns a table of CUE diagnostic paths for each document in a YAML stream.
/// Only explicit occurrences are recorded. An alias points to its own use site.
pub fn source_locations(src: &str) -> Result<Vec<HashMap<String, Location>>, ValidatorError> {
    let mut parser = YamlParser::new(src, Locations::default());
    parser.parse_stream()?;
    Ok(parser.records.documents)
}

pub(super) trait Record {
    fn document(&mut self, _offset: usize) {}
    fn key(&mut self, _key: &str, _offset: usize) {}
    fn element(&mut self, _index: usize, _offset: usize) {}
    fn value(&mut self, _src: &str, _offset: usize) {}
    fn end(&mut self) {}
}
impl Record for () {}

#[derive(Default)]
struct Locations {
    documents: Vec<HashMap<String, Location>>,
    path: String,
    parents: Vec<usize>,
}

impl Locations {
    fn insert(&mut self, start: usize) {
        self.documents.last_mut().expect("active document").insert(
            self.path.clone(),
            Location {
                key: start,
                value: start,
            },
        );
    }
}

impl Record for Locations {
    fn document(&mut self, offset: usize) {
        debug_assert!(self.parents.is_empty() && self.path.is_empty());
        self.documents.push(HashMap::new());
        self.insert(offset);
    }
    fn key(&mut self, key: &str, offset: usize) {
        self.parents.push(self.path.len());
        push_field(&mut self.path, key);
        self.insert(offset);
    }
    fn element(&mut self, index: usize, offset: usize) {
        self.parents.push(self.path.len());
        if !self.path.is_empty() {
            self.path.push('.');
        }
        let _ = write!(self.path, "{index}");
        self.insert(offset);
    }
    fn value(&mut self, src: &str, offset: usize) {
        let start = src.len() - src[offset..].trim_start_matches([' ', '\t']).len();
        let entry = self
            .documents
            .last_mut()
            .expect("active document")
            .get_mut(&self.path)
            .expect("active value");
        entry.value = start;
    }
    fn end(&mut self) {
        self.path
            .truncate(self.parents.pop().expect("paired location"));
    }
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
