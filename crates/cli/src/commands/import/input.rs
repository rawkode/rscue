//! Import mode selection, package traversal and non-CUE decoding.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use rscue_core::{MaterializedValue as Value, rawarg};
use rscue_loader::clean_path;
use rscue_stdlib::{
    json_fmt::{unmarshal_json, unmarshal_json_stream},
    yaml::parse_yaml_documents,
};

use super::{CliError, ImportArgs, plain};
use crate::error::path_error;

#[derive(Clone, Debug)]
pub(super) struct Input {
    pub path: PathBuf,
    pub mode: String,
}

impl Input {
    pub fn is_yaml(&self) -> bool {
        self.mode == "yaml"
            || !matches!(self.mode.as_str(), "json" | "jsonl")
                && matches!(extension(&self.path), "yaml" | "yml")
    }

    pub fn documents(&self, bytes: &[u8]) -> Result<Vec<Value>, CliError> {
        let error = |e: String| CliError::DataParse {
            path: self.path.clone(),
            message: e,
        };
        if self.mode == "binary" {
            return Ok(vec![Value::Bytes(Some(bytes.to_vec()))]);
        }
        let text = rscue_core::decode_source(bytes);
        if self.mode == "text" {
            return Ok(vec![Value::string(text)]);
        }
        if self.mode == "toml" {
            let value: toml::Table = toml::from_str(&text).map_err(|e| error(e.to_string()))?;
            return Ok(vec![toml_value(toml::Value::Table(value))?]);
        }
        if self.is_yaml() {
            return parse_yaml_documents(text.as_bytes()).map_err(|e| error(e.to_string()));
        }
        if matches!(extension(&self.path), "jsonl" | "ndjson") || self.mode == "jsonl" {
            let values =
                unmarshal_json_stream(text.as_bytes()).map_err(|e| error(e.to_string()))?;
            return Ok(match values {
                Value::List(data) => data.elements,
                other => vec![other],
            });
        }
        unmarshal_json(text.as_bytes())
            .map(|v| vec![v])
            .map_err(|e| error(e.to_string()))
    }
}

fn toml_value(v: toml::Value) -> Result<Value, CliError> {
    Ok(match v {
        toml::Value::Table(table) => {
            let mut m = rscue_core::MaterializedStruct::new();
            for (key, value) in table {
                m = m.with_field(key, toml_value(value)?);
            }
            Value::Struct(m)
        }
        toml::Value::Array(array) => Value::List(rscue_core::MaterializedList::closed(
            array
                .into_iter()
                .map(toml_value)
                .collect::<Result<_, _>>()?,
        )),
        toml::Value::String(s) => Value::string(s),
        toml::Value::Datetime(d) => Value::string(d.to_string()),
        toml::Value::Integer(i) => Value::int(i),
        toml::Value::Boolean(b) => Value::bool(b),
        toml::Value::Float(f) if f.is_finite() => {
            unmarshal_json(format!("{f:?}").as_bytes()).map_err(plain)?
        }
        toml::Value::Float(_) => return Err(plain("cannot import a non-finite TOML float")),
    })
}

fn extension(path: &Path) -> &str {
    path.extension().and_then(|s| s.to_str()).unwrap_or("")
}

fn recognized(mode: &str) -> bool {
    matches!(
        mode.split('+').next(),
        Some(
            "auto"
                | "data"
                | "json"
                | "jsonl"
                | "yaml"
                | "binary"
                | "text"
                | "toml"
                | "proto"
                | "openapi"
                | "jsonschema"
        )
    )
}

fn matches_mode(mode: &str, ext: &str) -> bool {
    let json = matches!(ext, "json" | "jsonl" | "ndjson");
    let yaml = matches!(ext, "yml" | "yaml");
    match mode.split('+').next().unwrap_or(mode) {
        "auto" | "data" => json || yaml,
        "json" => json,
        "yaml" => yaml,
        "jsonl" => ext == "jsonl" || ext == "ndjson",
        "toml" => ext == "toml",
        "text" => ext == "txt",
        "proto" => ext == "proto",
        "jsonschema" | "openapi" => json || yaml || ext == "cue",
        _ => false,
    }
}

pub(super) fn discover(dir: &Path, args: &ImportArgs) -> Result<Vec<Input>, CliError> {
    let matcher = args
        .name
        .as_ref()
        .map(|s| Regex::new(s))
        .transpose()
        .map_err(plain)?;
    let mut inputs = args.inputs.as_slice();
    let mut mode = "auto";
    if let Some((head, tail)) = inputs.split_first()
        && recognized(head)
    {
        mode = head;
        inputs = tail;
    }
    let mut files = BTreeMap::new();
    let mut saw_dir = false;
    let mut targets = Vec::new();
    for raw in inputs {
        if let Some((key, rest)) = raw.split_once(':')
            && recognized(key)
        {
            if rest.is_empty() {
                mode = key;
            } else {
                targets.push((key, rest));
            }
        } else {
            targets.push((mode, raw.as_str()));
        }
    }
    if targets.is_empty() {
        targets.push((mode, "."));
    }
    for (mode, name) in targets {
        let recurse = name == "..." || name.ends_with("/...");
        let base = if recurse {
            name.strip_suffix("...").unwrap_or(name)
        } else {
            name
        };
        let path = if base == "-" {
            PathBuf::from("-")
        } else {
            clean_path(&dir.join(rawarg::path(base)))
        };
        if !path.is_dir() {
            let mode = if mode == "auto" {
                match extension(&path) {
                    "proto" => "proto",
                    "toml" => "toml",
                    "txt" => "text",
                    _ => mode,
                }
            } else {
                mode
            };
            files.insert(path, mode.to_owned());
            continue;
        }
        saw_dir = true;
        let mut pending = vec![path];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(&folder).map_err(|e| path_error("read", &folder, e))? {
                let entry = entry.map_err(|e| path_error("read", &folder, e))?;
                let name = entry.file_name();
                if name == "cue.mod" || name.as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .map_err(|e| path_error("stat", &path, e))?;
                if kind.is_dir() && recurse && !path.join("cue.mod").exists() {
                    pending.push(path);
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let ext = extension(&path);
                let selected = if let Some(re) = &matcher {
                    re.is_match(&path.strip_prefix(dir).unwrap_or(&path).to_string_lossy())
                } else if !args.extensions.is_empty() {
                    args.extensions
                        .iter()
                        .any(|v| v.trim_start_matches('.') == ext)
                } else {
                    matches_mode(mode, ext)
                };
                if selected {
                    files.insert(path, mode.to_owned());
                }
            }
        }
    }
    if !saw_dir && matcher.is_some() {
        return Err(plain("use of -n/--name flag without a directory"));
    }
    Ok(files
        .into_iter()
        .map(|(path, mode)| Input { path, mode })
        .collect())
}
