//! Optional source mapping for structured data. Decoders that do not
//! request positions use the zero-sized recorder and retain no paths.
use std::fmt::Write;

use rscue_core::{diag::push_field, encoding::DataLocation as Location};

/// Start offsets of keys and values, indexed by their CUE diagnostic paths.
pub type SourceLocations = rustc_hash::FxHashMap<String, Location>;

pub(super) trait Record {
    fn document(&mut self, _offset: usize) {}
    fn key(&mut self, _key: &str, _offset: usize) {}
    fn json_key(&mut self, _key: &str, _offset: usize) {}
    fn element(&mut self, _index: usize, _offset: usize) {}
    fn value(&mut self, _src: &str, _offset: usize) {}
    fn end(&mut self) {}
}
impl Record for () {}

#[derive(Default)]
pub(crate) struct Locations {
    pub(crate) documents: Vec<SourceLocations>,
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
        self.documents.push(SourceLocations::default());
        self.insert(offset);
    }
    fn json_key(&mut self, key: &str, offset: usize) {
        // JSON identifiers point inside the quotes. String literals
        // retain the position of the opening quote.
        self.key(
            key,
            offset + usize::from(rscue_core::diag::is_unquoted_field(key)),
        );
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
