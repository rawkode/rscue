//! Interpret CLI file scopes independently from package paths. Only apply
//! implicit encodings to a final extension, never a module version suffix.
use std::path::Path;

use rscue_core::{FileSystem, rawarg};
use rscue_loader::module::parse_import_path;

use super::{ClassifiedInputs, CliError, DataFileSpec, DataFormat};

/// Split CLI arguments into CUE targets and data inputs. An empty list
/// selects the current package. Use checked_inputs to reject invalid scopes.
pub fn classify_inputs(
    work_dir: &Path,
    inputs: &[String],
    fs: &impl FileSystem,
) -> ClassifiedInputs {
    Plan::read(work_dir, inputs, fs).files
}

pub(crate) fn checked_inputs(
    work_dir: &Path,
    inputs: &[String],
    fs: &impl FileSystem,
) -> Result<ClassifiedInputs, CliError> {
    Plan::read(work_dir, inputs, fs).checked().map(|p| p.files)
}

#[derive(Default)]
pub(super) struct Plan<'a> {
    pub files: ClassifiedInputs,
    // A mode per data file distinguishes automatic schema detection from
    // explicitly requested data, without changing the DataFileSpec API.
    pub modes: Vec<Option<&'a str>>,
    problem: Option<String>,
}

impl<'a> Plan<'a> {
    pub fn checked(self) -> Result<Self, CliError> {
        if let Some(message) = self.problem {
            return Err(CliError::Plain(message));
        }
        Ok(self)
    }

    pub fn read(work_dir: &Path, inputs: &'a [String], fs: &impl FileSystem) -> Self {
        let mut plan = Self::default();
        if inputs.is_empty() {
            plan.files.cue_targets.push(".".to_owned());
        }

        // A separated qualifier applies until the next one. A joined form
        // ("yaml:-") only changes the current input.
        let mut scope = None;
        let mut pending = None;
        for raw in inputs {
            if let Some(prefix) = raw.strip_suffix(':')
                && !prefix.is_empty()
                && !prefix.contains(['/', '\\', '.', '@'])
            {
                if let Some(old) = pending {
                    plan.no_file(old);
                }
                if let Some(encoding) = input_encoding(prefix) {
                    scope = Some(encoding);
                    pending = Some(raw.as_str());
                    continue;
                } else {
                    plan.problem
                        .get_or_insert_with(|| format!("unknown filetype {prefix}"));
                }
            }
            pending = None;
            let (format, path) = raw
                .split_once(':')
                .and_then(|(prefix, rest)| input_encoding(prefix).map(|f| (Some(f), rest)))
                .unwrap_or((scope, raw));
            let (format, mode) = match format {
                Some(InputEncoding::Data(format)) => (format, None),
                Some(InputEncoding::Schema(mode)) => {
                    let path = rawarg::path(path);
                    let yaml = path
                        .extension()
                        .is_some_and(|ext| ext == "yaml" || ext == "yml");
                    (
                        if yaml {
                            DataFormat::Yaml
                        } else {
                            DataFormat::Json
                        },
                        Some(mode),
                    )
                }
                Some(InputEncoding::Cue) => {
                    plan.files.cue_targets.push(format!("cue:{path}"));
                    continue;
                }
                None if let Some(format) = Self::detect(work_dir, path, fs) => (format, Some("")),
                _ => {
                    plan.files.cue_targets.push(path.to_owned());
                    continue;
                }
            };
            plan.files.data_files.push(DataFileSpec {
                path: rawarg::path(path).into_owned(),
                format,
            });
            plan.modes.push(mode);
        }
        if let Some(old) = pending {
            plan.no_file(old);
        }
        plan
    }

    fn no_file(&mut self, qualifier: &str) {
        self.problem
            .get_or_insert_with(|| format!("scoped qualifier {qualifier:?} without file"));
    }

    fn detect(work_dir: &Path, raw: &str, fs: &impl FileSystem) -> Option<DataFormat> {
        if raw == "-"
            || raw.contains(':')
            || raw.ends_with(['/', '\\'])
            || raw.contains("...")
            || parse_import_path(raw).has_target_version()
        {
            return None;
        }
        let path = rawarg::path(raw);
        let ext = path.extension()?;
        if ext == "cue" || fs.is_dir(&work_dir.join(&path)) {
            return None;
        }
        let ext = rawarg::decode(ext);
        match ext.to_ascii_lowercase().as_str() {
            "json" => Some(DataFormat::Json),
            "jsonl" | "ndjson" | "ldjson" => Some(DataFormat::JsonLines),
            "toml" => Some(DataFormat::Toml),
            "yaml" | "yml" => Some(DataFormat::Yaml),
            "txt" => Some(DataFormat::Text),
            "wasm" => Some(DataFormat::Binary),
            _ => None,
        }
    }
}

pub(super) fn uses_stdin(raw: &str) -> bool {
    raw == "-" || raw.strip_suffix(":-").and_then(input_encoding).is_some()
}

#[derive(Clone, Copy)]
enum InputEncoding<'a> {
    Cue,
    Data(DataFormat),
    Schema(&'a str),
}

fn input_encoding(prefix: &str) -> Option<InputEncoding<'_>> {
    Some(match prefix {
        "cue" => InputEncoding::Cue,
        "json" => InputEncoding::Data(DataFormat::Json),
        "jsonl" | "ndjson" | "ldjson" => InputEncoding::Data(DataFormat::JsonLines),
        "yaml" | "yml" => InputEncoding::Data(DataFormat::Yaml),
        "toml" => InputEncoding::Data(DataFormat::Toml),
        "text" => InputEncoding::Data(DataFormat::Text),
        "binary" => InputEncoding::Data(DataFormat::Binary),
        _ if matches!(prefix.split('+').next(), Some("jsonschema" | "openapi")) => {
            InputEncoding::Schema(prefix)
        }
        _ => return None,
    })
}
