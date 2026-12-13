//! Interpret schema documents before loading their data. Explicit data
//! encodings suppress detection, and JSONL feeds remain lazy.
use super::*;
use crate::args::ConversionArgs;
use crate::commands::schema;
use rscue_core::ValueView;
use rscue_loader::{FastHeaderScanner, HeaderScanner};
use serde_json::Value;

pub(super) struct Schema {
    path: PathBuf,
    source: String,
    original: String,
    schema: Value,
}

pub(super) enum Feed<'a> {
    File(&'a DataFileSpec),
    Parsed(Vec<DataDocument>),
}

impl Feed<'_> {
    pub(super) fn read(self, dir: &Path, fs: &impl FileSystem) -> documents::Documents {
        match self {
            Self::File(spec) => documents::read(dir, spec, fs),
            Self::Parsed(docs) => Box::new(docs.into_iter().map(Ok)),
        }
    }
}

#[derive(Default)]
pub(super) struct Prepared<'a> {
    pub schemas: Vec<Schema>,
    pub feeds: Vec<Feed<'a>>,
    pub original_inputs: origins::Inputs,
}

pub(super) fn prepare<'a>(
    dir: &Path,
    files: &'a [DataFileSpec],
    modes: &[Option<&str>],
    fs: &impl FileSystem,
) -> Result<Prepared<'a>, CliError> {
    let mut out = Prepared::default();
    for (spec, mode) in files.iter().zip(modes) {
        if spec.format == DataFormat::JsonLines {
            out.feeds.push(Feed::File(spec));
            continue;
        }
        let src = fs
            .read_source(&dir.join(&spec.path))
            .map_err(|err| CliError::DataParse {
                path: spec.path.clone(),
                message: err.to_string(),
            })?;
        let name = rawarg::decode(spec.path.as_os_str());
        if let Some(mode) =
            mode.filter(|_| matches!(spec.format, DataFormat::Json | DataFormat::Yaml))
            && let Some(schema) =
                schema::read_schema(&src, &name, mode, spec.format == DataFormat::Yaml)?
        {
            let explicit = mode.split('+').any(|s| s == "openOnlyWhenExplicit");
            let source = schema::convert(
                std::slice::from_ref(&schema),
                &ConversionArgs::default(),
                explicit,
            )?;
            out.schemas.push(Schema {
                path: spec.path.clone(),
                source,
                original: src,
                schema: schema.0,
            });
        } else {
            out.feeds
                .push(Feed::Parsed(parse_data_bytes(spec, src.as_bytes())?));
            out.original_inputs
                .insert(name.into_owned(), (spec.format, src));
        }
    }
    Ok(out)
}

pub(super) fn attach(
    schemas: &[Schema],
    loaded: &mut LoadResult,
    map: &mut InMemorySourceMap,
) -> Result<(), CliError> {
    let &[root] = loaded.roots.as_slice() else {
        return Err(CliError::Usage(
            "cannot combine schemas with multiple packages".into(),
        ));
    };
    let pkg = &mut loaded.packages[root];
    for schema in schemas {
        let header = FastHeaderScanner.scan_header(&schema.path, &schema.source)?;
        for import in &header.imports {
            if !pkg.stdlib_imports.contains(&import.raw_path) {
                pkg.stdlib_imports.push(import.raw_path.clone());
            }
        }
        let file_id = map.add_file(
            format!("<converted {}>", schema.path.display()),
            schema.source.clone(),
        );
        pkg.files.push(LoadedFile {
            file_id,
            path: schema.path.clone(),
            header,
        });
    }
    Ok(())
}

/// Only translate a conflict the evaluator actually found. If either location
/// is ambiguous, leave the normal evaluator diagnostic in place.
pub(super) fn report_type_conflict(
    schemas: &[Schema],
    value: &EvaluatedValue,
    doc: &DataDocument,
    dir: &Path,
    fs: &impl FileSystem,
) -> Result<(), CliError> {
    if schemas.is_empty() || doc.doc_index != 0 {
        return Ok(());
    }
    let MaterializedValue::Struct(data) = &doc.value else {
        return Ok(());
    };
    for (key, (_, input)) in &data.fields {
        let Some(error) = value.lookup_field(key).and_then(|v| v.bottom_info()) else {
            continue;
        };
        if !error.message.contains("mismatched types") {
            continue;
        }
        for schema in schemas {
            let Some(ty) = schema.schema["properties"][key]["type"].as_str() else {
                continue;
            };
            let expected = match ty {
                "integer" => "int",
                "boolean" => "bool",
                "array" => "list",
                "object" => "struct",
                other => other,
            };
            let actual = match input {
                MaterializedValue::String(_) => "string",
                MaterializedValue::Int(_) => "int",
                MaterializedValue::Float(_) => "float",
                MaterializedValue::Bool(_) => "bool",
                MaterializedValue::Null => "null",
                _ => continue,
            };
            if actual == expected || expected == "number" && matches!(actual, "int" | "float") {
                continue;
            }
            let Ok(data) = fs.read_source(&dir.join(&doc.path)) else {
                continue;
            };
            let Some((_, offset)) = field_location(&data, key) else {
                continue;
            };
            let Some((_, start)) = field_location(&schema.original, key) else {
                continue;
            };
            let Some((pos, _)) = next_field(&schema.original[start..], "type") else {
                continue;
            };
            let mut locations = [
                position(&doc.path, &data, offset),
                position(&schema.path, &schema.original, start + pos),
            ];
            // Go sorts the source filenames before adding the display prefix.
            locations.sort_by(|a, b| a.trim_start_matches("./").cmp(b.trim_start_matches("./")));
            let literal = materialized_to_cue_expr(input);
            return Err(CliError::Plain(format!(
                "{key}: conflicting values {literal} and {expected} (mismatched types {actual} and {expected}):\n    {}\n    {}",
                locations[0], locations[1],
            )));
        }
    }
    Ok(())
}

fn position(path: &Path, text: &str, offset: usize) -> String {
    let (row, col) = rscue_loader::syntax::line_column(text, offset);
    let name = rawarg::decode(path.as_os_str());
    let prefix = if path.is_absolute() || name.starts_with('.') || name == "-" {
        ""
    } else {
        "./"
    };
    format!("{prefix}{name}:{row}:{col}")
}

fn field_location(text: &str, key: &str) -> Option<(usize, usize)> {
    let (label, value) = next_field(text, key)?;
    next_field(&text[value..], key)
        .is_none()
        .then_some((label, value))
}

fn next_field(text: &str, key: &str) -> Option<(usize, usize)> {
    let quoted = serde_json::to_string(key).ok()?;
    let pat = regex::Regex::new(&format!(
        r#"(?m)(?:^|[{{,])\s*({}|{})\s*:\s*"#,
        regex::escape(&quoted),
        regex::escape(key)
    ))
    .ok()?;
    let m = pat.captures(text)?;
    let label = m.get(1)?;
    Some((
        label.start() + usize::from(label.as_str().starts_with('"')),
        m.get(0)?.end(),
    ))
}
/// The synthetic field used for -d is an implementation detail. On failure,
/// recover locations from the original documents only when the match is
/// unique. No source lookup is needed for a successful streamed validation.
pub(super) fn report_selected_conflict(
    selectors: &[String],
    package: &LoadedPackage,
    sources: &InMemorySourceMap,
    value: &EvaluatedValue,
    doc: &DataDocument,
    dir: &Path,
    fs: &impl FileSystem,
) -> Result<(), CliError> {
    use rscue_core::{BottomKind, SourceFile};
    let [selector] = selectors else {
        return Ok(());
    };
    if doc.doc_index != 0 || doc.path.extension().is_none_or(|ext| ext != "json") {
        return Ok(());
    }
    let Some(first) = crate::diag::collect_value_diagnostics(value, false)
        .hard_errors
        .into_iter()
        .next()
    else {
        return Ok(());
    };
    if let Some(key) = first.message.strip_suffix(": field not allowed")
        && let MaterializedValue::Struct(data) = &doc.value
        && data.fields.contains_key(key)
        && let Ok(text) = fs.read_source(&dir.join(&doc.path))
        && let Some((start, _)) = field_location(&text, key)
    {
        return Err(CliError::Plain(format!(
            "{}:\n    {}",
            first.message,
            position(&doc.path, &text, start)
        )));
    }
    let Some(bottom) = value.bottom_info() else {
        return Ok(());
    };
    if bottom.kind != BottomKind::Conflict
        || !first.message.starts_with("conflicting values ")
        || !selector
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '#' | '$'))
    {
        return Ok(());
    }
    let Ok(data) = fs.read_source(&dir.join(&doc.path)) else {
        return Ok(());
    };
    let actual = materialized_to_cue_expr(&doc.value);
    let Some(expected) = first
        .message
        .strip_prefix("conflicting values ")
        .and_then(|s| {
            s.strip_prefix(&format!("{actual} and "))
                .or_else(|| s.strip_suffix(&format!(" and {actual}")))
        })
    else {
        return Ok(());
    };
    let mut found = None;
    for file in &package.files {
        let Some(src) = sources.get_file(file.file_id) else {
            continue;
        };
        let Some((_, offset)) = field_location(src.source(), selector) else {
            continue;
        };
        let Some(rest) = src.source()[offset..].strip_prefix(expected) else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with(|c: char| c.is_whitespace() || c == ',') {
            continue;
        }
        if found.is_some() {
            return Ok(());
        }
        found = Some(position(
            file.path.strip_prefix(dir).unwrap_or(&file.path),
            src.source(),
            offset,
        ));
    }
    if let Some(schema) = found {
        let mut locations = [
            schema,
            position(&doc.path, &data, data.len() - data.trim_start().len()),
        ];
        // Go sorts the source filenames before adding the display prefix.
        locations.sort_by(|a, b| a.trim_start_matches("./").cmp(b.trim_start_matches("./")));
        return Err(CliError::Plain(format!(
            "conflicting values {expected} and {actual}:\n    {}\n    {}",
            locations[0], locations[1]
        )));
    }
    Ok(())
}
