//! Interpret CLI file scopes independently from package paths. Only apply
//! implicit encodings to a final extension, never a module version suffix.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rscue_core::{FileSystem, rawarg};
use rscue_loader::import_path::clean_path;
use rscue_loader::module::parse_import_path;
use rscue_parser::FileForm;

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

type InputForms = BTreeMap<PathBuf, FileForm>;

pub(crate) fn checked_inputs(
    work_dir: &Path,
    inputs: &[String],
    fs: &impl FileSystem,
) -> Result<(ClassifiedInputs, InputForms), CliError> {
    Plan::read(work_dir, inputs, fs)
        .checked()
        .map(|p| (p.files, p.forms))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputMode<'a> {
    Auto,
    Data,
    Schema(&'a str),
    Protobuf,
}

#[derive(Default)]
pub(super) struct Plan<'a> {
    pub files: ClassifiedInputs,
    pub forms: InputForms,
    // A mode per data file distinguishes automatic schema detection from
    // explicitly requested data, without changing the DataFileSpec API.
    pub modes: Vec<InputMode<'a>>,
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
                match Scope::parse(prefix) {
                    Ok(new) => {
                        scope = Some(new);
                        pending = Some(raw.as_str());
                    }
                    Err(message) => {
                        plan.problem.get_or_insert(message);
                    }
                }
                continue;
            }
            pending = None;
            let (current, path) = match raw.split_once(':') {
                Some((prefix, path)) if Scope::recognized(prefix) => match Scope::parse(prefix) {
                    Ok(current) => (Some(current), path),
                    Err(message) => {
                        plan.problem.get_or_insert(message);
                        continue;
                    }
                },
                _ => (scope, raw.as_str()),
            };
            let mut format = current.and_then(|s| s.encoding);
            let protobuf = current.is_some_and(|s| s.protobuf);
            let form = current.and_then(|s| s.form);
            if form.is_some() || protobuf {
                let name = rawarg::path(path);
                if format.is_none() {
                    format = if path == "-" || name.extension().is_some_and(|ext| ext == "cue") {
                        Some(InputEncoding::Cue)
                    } else if let Some(format) = Self::detect(work_dir, path, fs) {
                        Some(InputEncoding::Data(format))
                    } else {
                        let message = match name.extension() {
                            Some(ext) => format!("unknown file extension .{}", rawarg::decode(ext)),
                            None => format!("no encoding specified for file {path:?}"),
                        };
                        plan.problem.get_or_insert(message);
                        continue;
                    };
                }
                if matches!(format, Some(InputEncoding::Cue)) {
                    if protobuf {
                        plan.problem.get_or_insert(
                            "no schema specified for protobuf interpretation.".into(),
                        );
                    }
                    if let Some(form) = form.filter(|f| *f != FileForm::Schema) {
                        plan.forms.insert(clean_path(&work_dir.join(name)), form);
                    }
                }
            }
            let (format, mode) = match format {
                Some(InputEncoding::Data(format)) => (format, InputMode::Data),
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
                        InputMode::Schema(mode),
                    )
                }
                Some(InputEncoding::Cue) => {
                    plan.files.cue_targets.push(format!("cue:{path}"));
                    continue;
                }
                None if let Some(format) = Self::detect(work_dir, path, fs) => {
                    (format, InputMode::Auto)
                }
                _ => {
                    plan.files.cue_targets.push(path.to_owned());
                    continue;
                }
            };
            plan.files.data_files.push(DataFileSpec {
                path: rawarg::path(path).into_owned(),
                format,
            });
            plan.modes
                .push(if protobuf { InputMode::Protobuf } else { mode });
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
    raw == "-"
        || raw
            .strip_suffix(":-")
            .is_some_and(|s| Scope::parse(s).is_ok())
}

#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    encoding: Option<InputEncoding<'a>>,
    form: Option<FileForm>,
    protobuf: bool,
}

impl<'a> Scope<'a> {
    fn recognized(s: &str) -> bool {
        let first = s.split('+').next().unwrap_or_default();
        first == "pb" || FileForm::parse(first).is_some() || input_encoding(first).is_some()
    }

    fn parse(prefix: &'a str) -> Result<Self, String> {
        let mut scope = Self::default();
        // Schema interpretation has its own options, including version,
        // dialect and the underlying JSON or YAML encoding.
        if prefix.split('+').any(|tag| tag == "pb")
            && prefix
                .split('+')
                .any(|tag| matches!(tag, "jsonschema" | "openapi"))
        {
            return Err("invalid tag combination".into());
        }
        if let Some(enc @ InputEncoding::Schema(_)) = input_encoding(prefix) {
            scope.encoding = Some(enc);
            return Ok(scope);
        }
        for part in prefix.split('+') {
            if part == "pb" {
                scope.protobuf = true;
            } else if let Some(form) = FileForm::parse(part) {
                if scope.form.replace(form).is_some() {
                    return Err("invalid tag combination".into());
                }
            } else if let Some(encoding) = input_encoding(part) {
                if scope.encoding.replace(encoding).is_some() {
                    return Err("invalid tag combination".into());
                }
            } else {
                let key = part.split_once('=').map_or(part, |(key, _)| key);
                if matches!(key, "compact" | "indentSequences") {
                    // These parameters affect only encoding. Validate them
                    // even for an input so an unknown option isn't ignored.
                    match scope.encoding {
                        Some(InputEncoding::Cue) => {
                            crate::args::OutputFormatArg::parse(&format!("cue+{part}"))?
                        }
                        Some(InputEncoding::Data(DataFormat::Json)) => {
                            crate::args::OutputFormatArg::parse(&format!("json+{part}"))?
                        }
                        Some(InputEncoding::Data(DataFormat::Yaml)) => {
                            crate::args::OutputFormatArg::parse(&format!("yaml+{part}"))?
                        }
                        _ => return Err(format!("tag {key} is not allowed in this context")),
                    };
                } else {
                    return Err(format!("unknown filetype {key}"));
                }
            }
        }
        Ok(scope)
    }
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
