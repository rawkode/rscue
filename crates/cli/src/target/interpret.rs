//! Interpret schema documents before loading their data. Explicit data
//! encodings suppress detection, and JSONL feeds remain lazy.
use super::inputs::InputMode;
use super::*;
use crate::args::ConversionArgs;
use crate::commands::schema;
use rscue_loader::{FastHeaderScanner, HeaderScanner};

pub(super) struct Schema {
    path: PathBuf,
    source: String,
}

pub(super) struct Feed<'a> {
    spec: &'a DataFileSpec,
    parsed: Option<Vec<DataDocument>>,
    pub protobuf: bool,
}

impl Feed<'_> {
    pub(super) fn path(&self) -> &Path {
        &self.spec.path
    }

    pub(super) fn read(self, dir: &Path, fs: &impl FileSystem) -> documents::Documents {
        match self.parsed {
            Some(docs) => Box::new(docs.into_iter().map(Ok)),
            None => documents::read(dir, self.spec, fs),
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
    modes: &[InputMode<'_>],
    fs: &impl FileSystem,
) -> Result<Prepared<'a>, CliError> {
    let mut out = Prepared::default();
    for (spec, &mode) in files.iter().zip(modes) {
        let protobuf = mode == InputMode::Protobuf;
        if matches!(
            spec.format,
            DataFormat::JsonLines | DataFormat::Binary | DataFormat::Text
        ) {
            out.feeds.push(Feed {
                spec,
                parsed: None,
                protobuf,
            });
            continue;
        }
        let src = fs
            .read_source(&dir.join(&spec.path))
            .map_err(|err| CliError::DataParse {
                path: spec.path.clone(),
                message: err.to_string(),
            })?;
        let name = rawarg::decode(spec.path.as_os_str());
        let schema_mode = match mode {
            InputMode::Auto => Some(""),
            InputMode::Schema(tags) => Some(tags),
            InputMode::Data | InputMode::Protobuf => None,
        };
        if let Some(mode) = schema_mode
            && matches!(spec.format, DataFormat::Json | DataFormat::Yaml)
            && let Some(schema) =
                schema::read_schema(&src, &name, mode, spec.format == DataFormat::Yaml)?
        {
            let explicit = mode.split('+').any(|s| s == "openOnlyWhenExplicit");
            let source = schema::convert(
                std::slice::from_ref(&schema),
                &ConversionArgs::default(),
                explicit,
            )?;
            out.original_inputs.insert(
                converted_name(&spec.path),
                super::OriginalInput::new(spec.format, src),
            );
            out.schemas.push(Schema {
                path: spec.path.clone(),
                source,
            });
        } else {
            out.feeds.push(Feed {
                spec,
                parsed: Some(parse_data_text(spec, &src)?),
                protobuf,
            });
            out.original_inputs.insert(
                name.into_owned(),
                super::OriginalInput::new(spec.format, src),
            );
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
        let file_id = map.add_file(converted_name(&schema.path), schema.source.clone());
        pkg.files.push(LoadedFile {
            file_id,
            path: schema.path.clone(),
            header,
        });
    }
    Ok(())
}

fn converted_name(path: &Path) -> String {
    format!("<converted {}>", rawarg::decode(path.as_os_str()))
}
