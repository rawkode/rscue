//! Project failed data inputs back onto their decoded source text. Only build
//! position tables for failing inputs. A JSONL stream is never buffered here.
use std::collections::{BTreeMap, HashMap};

use rscue_core::{
    Diagnostic, FileId, InMemorySourceMap, SourceFile, SourceMap, Span, encoding::DataLocation,
};

use super::{DataFormat, EvalBatch};

pub(super) type Inputs = BTreeMap<String, (DataFormat, String)>;

struct Document {
    file: FileId,
    locations: HashMap<String, DataLocation>,
}

impl EvalBatch {
    pub(crate) fn locate_errors(&mut self, errors: &mut [Diagnostic]) {
        if self.original_inputs.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.original_inputs);
        let mut documents = HashMap::new();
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
                let mut location_path = path;
                // A missing field has no position of its own. CUE points at
                // the nearest present parent object and the schema declaration.
                if required {
                    while !location_path.is_empty() {
                        location_path = location_path.rsplit_once('.').map_or("", |(p, _)| p);
                        if doc.locations.contains_key(location_path) {
                            break;
                        }
                    }
                }
                if let Some(position) = doc.locations.get(location_path) {
                    let offset = if key { position.key } else { position.value };
                    if let Ok(offset) = u32::try_from(offset) {
                        *span = Span::new(doc.file, offset, offset);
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
    let Some((format, text)) = inputs.remove(name) else {
        return;
    };
    let locations = match format {
        DataFormat::Json | DataFormat::Yaml => rscue_stdlib::yaml::source_locations(&text),
        DataFormat::Toml => {
            rscue_stdlib::pkg::encoding_toml::source_locations(&text).map(|table| vec![table])
        }
        DataFormat::JsonLines => return,
    };
    // The source was already decoded by the selected format's parser.
    // Diagnostic lookup may fail independently, for example on a JSON
    // escape unsupported by the YAML flow parser. Preserve the prior error.
    let Ok(locations) = locations else {
        return;
    };
    let file = sources.add_file(name, text);
    for (i, locations) in locations.into_iter().enumerate() {
        let label = if i == 0 {
            name.to_owned()
        } else {
            format!("{name}#{}", i + 1)
        };
        documents.insert(label, Document { file, locations });
    }
}
