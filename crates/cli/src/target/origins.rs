//! Project failed data inputs back onto their decoded source text. Only build
//! position tables for failing inputs. A JSONL stream is never buffered here.
use std::collections::{BTreeMap, HashMap};

use rscue_core::{
    Diagnostic, FileId, InMemorySourceMap, SourceFile, SourceMap, Span, encoding::DataLocation,
};

use super::{DataFormat, EvalBatch};

pub(super) type Inputs = BTreeMap<String, super::OriginalInput>;

struct Document {
    file: FileId,
    schema: bool,
    json: bool,
    placed: bool,
    locations: HashMap<String, DataLocation>,
}

impl EvalBatch {
    /// A selected schema unifies each row independently. Its rejected fields
    /// remain as bottom values in that row, including their paths. Reuse the
    /// same diagnostic mapping as streaming validation without retaining a
    /// second copy of every decoded document.
    pub(crate) fn locate_row(
        &self,
        index: usize,
        collected: &mut crate::diag::CollectedValidation,
    ) {
        if collected.is_clean() || self.source_map.file_by_path("<schema-expr>").is_none() {
            return;
        }
        let (name, data) = &self.items[index];
        if let Some(file) = self.source_map.file_by_path(name) {
            ValidationInput {
                span: Span::new(file, 0, 0),
                sources: &self.source_map,
                data,
            }
            .locate(collected);
        }
    }

    pub(crate) fn locate_errors(&mut self, errors: &mut [Diagnostic]) {
        if self.original_inputs.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.original_inputs);
        let mut documents = HashMap::new();
        // A missing field may have only a schema span. In a placed document
        // the containing object identifies the corresponding source record.
        if errors
            .iter()
            .any(|d| d.message.ends_with("field is required but not present"))
        {
            let placed = pending
                .iter()
                .filter(|(_, d)| !d.placements.is_empty())
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            for name in placed {
                load(&name, &mut pending, &mut documents, &mut self.source_map);
            }
        }
        for error in errors {
            let Some(path) = error.value_path.as_deref() else {
                continue;
            };
            let key = error.message.ends_with("field not allowed");
            let required = error.message.ends_with("field is required but not present");
            for span in std::iter::once(&mut error.span)
                .chain(error.secondary.iter_mut().map(|s| &mut s.span))
            {
                let Some(file) = self.source_map.get_file(span.file) else {
                    continue;
                };
                let name = file.path().to_owned();
                if !documents.contains_key(&name) {
                    load(&name, &mut pending, &mut documents, &mut self.source_map);
                }
                let Some(doc) = documents.get(&name) else {
                    continue;
                };
                let type_path;
                let mut location_path = if doc.schema {
                    if !error.message.contains("mismatched types") {
                        continue;
                    }
                    type_path = schema_type(path);
                    &type_path
                } else {
                    path
                };
                // A missing field has no position of its own. CUE points at
                // the nearest present parent object and the schema declaration.
                if required {
                    while !location_path.is_empty() {
                        let last = segments(location_path).last().unwrap_or_default();
                        let n = location_path.len().saturating_sub(last.len() + 1);
                        location_path = &location_path[..n];
                        if doc.locations.contains_key(location_path) {
                            break;
                        }
                    }
                }
                if let Some(position) = doc.locations.get(location_path) {
                    let offset = if key || doc.schema {
                        // JSON positions refer to the first byte inside the key's quotes.
                        position.key + usize::from(doc.json)
                    } else {
                        position.value
                    };
                    if let Ok(offset) = u32::try_from(offset) {
                        *span = Span::new(doc.file, offset, offset);
                    }
                }
            }
            if required {
                let last = segments(path).last().unwrap_or_default();
                let parent = &path[..path.len().saturating_sub(last.len() + 1)];
                for doc in documents.values().filter(|d| d.placed) {
                    if let Some(position) = doc.locations.get(parent)
                        && let Ok(offset) = u32::try_from(position.value)
                        && error.span.file != doc.file
                        && !error.secondary.iter().any(|s| s.span.file == doc.file)
                    {
                        error
                            .secondary
                            .push(rscue_core::SecondarySpan::bare(Span::new(
                                doc.file, offset, offset,
                            )));
                    }
                }
            }
        }
    }
}

fn load(
    label: &str,
    inputs: &mut Inputs,
    documents: &mut HashMap<String, Document>,
    sources: &mut InMemorySourceMap,
) {
    let name = if inputs.contains_key(label) {
        label
    } else if let Some((name, n)) = label.rsplit_once('#')
        && n.parse::<usize>().is_ok()
    {
        name
    } else {
        return;
    };
    let Some(super::OriginalInput {
        format,
        source: text,
        placements,
    }) = inputs.remove(name)
    else {
        return;
    };
    let locations = match format {
        DataFormat::Json | DataFormat::Yaml => rscue_stdlib::yaml::source_locations(&text),
        DataFormat::Toml => {
            rscue_stdlib::pkg::encoding_toml::source_locations(&text).map(|table| vec![table])
        }
        DataFormat::JsonLines | DataFormat::Binary | DataFormat::Text => return,
    };
    // The source was already decoded by the selected format's parser.
    // Diagnostic lookup may fail independently, for example on a JSON
    // escape unsupported by the YAML flow parser. Preserve the prior error.
    let Ok(mut locations) = locations else {
        return;
    };
    let placed = !placements.is_empty();
    if placed {
        // Each placed file becomes one synthesized CUE file, including
        // when the input was a YAML stream with several documents.
        let mut mapped = HashMap::new();
        for (index, prefix) in placements {
            let Some(values) = locations.get_mut(index) else {
                continue;
            };
            for (relative, location) in values.drain() {
                let mut path = prefix.clone();
                rscue_core::diag::push_relative_path(&mut path, &relative);
                mapped.insert(path, location);
            }
        }
        locations = vec![mapped];
    }
    let converted = name
        .strip_prefix("<converted ")
        .and_then(|n| n.strip_suffix('>'));
    let file = sources.add_file(converted.unwrap_or(name), text);
    for (i, locations) in locations.into_iter().enumerate() {
        let label = if i == 0 {
            name.to_owned()
        } else {
            format!("{name}#{}", i + 1)
        };
        documents.insert(
            label,
            Document {
                file,
                schema: converted.is_some(),
                json: format == DataFormat::Json,
                placed,
                locations,
            },
        );
    }
}

/// The source id is reserved only for the lifetime of a successful row.
/// Failed rows retain it so their diagnostics can be mapped after streaming.
pub(crate) struct ValidationInput<'a> {
    pub span: Span,
    pub sources: &'a InMemorySourceMap,
    pub data: &'a dyn rscue_core::ValueView,
}

impl ValidationInput<'_> {
    pub fn locate(&self, collected: &mut crate::diag::CollectedValidation) {
        let synthetic = |span: Span| {
            self.sources
                .get_file(span.file)
                .is_some_and(|f| matches!(f.path(), "<eval-expr>" | "<schema-expr>"))
        };
        for issue in &mut collected.hard_errors {
            if issue.message.ends_with("field not allowed")
                && let Some(path) = issue.value_path.as_deref()
                && !path.is_empty()
                && contains_field(self.data, path)
            {
                issue.span = self.span;
                issue.secondary.clear();
            } else if issue.message.contains("conflicting values ") {
                // A reference supplied to -d has both its temporary selector
                // and a declaration. Only hide the selector if the definition
                // and the input are independently available.
                let is_definition = |span: Span| {
                    !span.is_dummy() && span.file != self.span.file && !synthetic(span)
                };
                if synthetic(issue.span)
                    && let Some(i) = issue.secondary.iter().position(|s| is_definition(s.span))
                {
                    issue.span = issue.secondary.remove(i).span;
                }
                if is_definition(issue.span)
                    || issue.secondary.iter().any(|s| is_definition(s.span))
                {
                    issue.secondary.retain(|s| !synthetic(s.span));
                }
            }
        }
        for issue in &mut collected.incomplete_errors {
            if issue.message.ends_with("field is required but not present") {
                if !issue.span.is_dummy() {
                    issue
                        .secondary
                        .push(rscue_core::SecondarySpan::bare(issue.span));
                }
                issue.span = self.span;
            }
        }
    }
}

// Diagnostic labels are already CUE-quoted. Split on separators outside
// strings, keeping literal dots in names such as "example.org/label".
pub(super) fn segments(mut path: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if path.is_empty() {
            return None;
        }
        let mut quoted = false;
        let mut chars = path.char_indices();
        while let Some((offset, ch)) = chars.next() {
            match ch {
                '\\' if quoted => {
                    chars.next();
                }
                '"' => quoted = !quoted,
                '.' if !quoted => {
                    let field = &path[..offset];
                    path = &path[offset + 1..];
                    return Some(field);
                }
                _ => {}
            }
        }
        Some(std::mem::take(&mut path))
    })
}

fn contains_field(mut data: &dyn rscue_core::ValueView, path: &str) -> bool {
    for part in segments(path) {
        let field = if let Ok(index) = part.parse() {
            data.list_elem(index)
        } else if part.starts_with('"') {
            serde_json::from_str::<String>(part)
                .ok()
                .and_then(|k| data.lookup_field(&k))
        } else {
            data.lookup_field(part)
        };
        match field {
            Some(child) => data = child,
            None => return false,
        }
    }
    true
}

fn schema_type(path: &str) -> String {
    let mut result = String::new();
    for part in segments(path) {
        if part.parse::<usize>().is_ok() {
            result.push_str("items.");
        } else {
            result.push_str("properties.");
            result.push_str(part);
            result.push('.');
        }
    }
    result.push_str("type");
    result
}
