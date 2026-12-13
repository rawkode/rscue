//! Preserve key and value locations while lowering embedded documents.
use std::fmt::Write;

use rscue_core::{
    FileId, InMemorySourceMap, SourceFile, Span,
    diag::{push_field, push_relative_path},
};
use rscue_stdlib::SourceLocations;
use rustc_hash::FxHashMap;

use super::EmbedKind;

/// The public HIR injector only borrows its caller's map, so it retains
/// attribute locations. Sessions can register the data alongside the CUE.
pub(crate) enum Sources<'a> {
    ReadOnly(&'a InMemorySourceMap),
    Session(&'a mut InMemorySourceMap),
}

impl Sources<'_> {
    pub(super) fn get(&self) -> &InMemorySourceMap {
        match self {
            Self::ReadOnly(map) => map,
            Self::Session(map) => map,
        }
    }
}

#[derive(Default)]
pub(super) struct Positions {
    // Most attributes embed one JSON or YAML document. Keep its path
    // table as-is. A glob or a stream needs prefixes to distinguish inputs.
    single: Option<(FileId, SourceLocations)>,
    by_path: FxHashMap<String, (Span, Span)>,
    pub(super) path: String,
}

impl Positions {
    pub(super) fn spans(&self, fallback: Span) -> (Span, Span) {
        if let Some((file, locations)) = &self.single {
            if let Some(offset) = locations.get(&self.path)
                && let (Ok(key), Ok(value)) =
                    (u32::try_from(offset.key), u32::try_from(offset.value))
            {
                return (Span::new(*file, key, key), Span::new(*file, value, value));
            }
            return (fallback, fallback);
        }
        self.by_path
            .get(&self.path)
            .copied()
            .unwrap_or((fallback, fallback))
    }

    pub(super) fn push_index(&mut self, index: usize) {
        if !self.path.is_empty() {
            self.path.push('.');
        }
        let _ = write!(self.path, "{index}");
    }

    pub(super) fn tracked(&mut self) -> Option<&mut Self> {
        (self.single.is_some() || !self.by_path.is_empty()).then_some(self)
    }

    pub(super) fn register(
        &mut self,
        source: &dyn SourceFile,
        kind: EmbedKind,
        glob: bool,
        mut documents: Vec<SourceLocations>,
    ) {
        let file = source.id();
        if !glob && matches!(kind, EmbedKind::Json | EmbedKind::Yaml) {
            self.single = documents.pop().map(|positions| (file, positions));
            return;
        }
        let mut prefix = String::new();
        if glob {
            push_field(&mut prefix, source.path());
        }
        let parent = prefix.len();
        for (index, locations) in documents.into_iter().enumerate() {
            prefix.truncate(parent);
            if matches!(kind, EmbedKind::Jsonl) {
                push_relative_path(&mut prefix, &index.to_string());
            }
            self.by_path.reserve(locations.len());
            for (path, location) in locations {
                let (Ok(key), Ok(value)) =
                    (u32::try_from(location.key), u32::try_from(location.value))
                else {
                    continue;
                };
                // A TOML table header declares a key, with no literal
                // object value to cite for a missing field. Inline tables
                // and dotted assignments do have value locations.
                let value_span = if matches!(kind, EmbedKind::Toml)
                    && !path.is_empty()
                    && value <= key
                    && source.source().as_bytes().get(location.value) == Some(&b'[')
                {
                    Span::dummy()
                } else {
                    Span::new(file, value, value)
                };
                let path = if prefix.is_empty() {
                    path
                } else {
                    let mut combined = prefix.clone();
                    push_relative_path(&mut combined, &path);
                    combined
                };
                self.by_path
                    .insert(path, (Span::new(file, key, key), value_span));
            }
        }
    }
}
