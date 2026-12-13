//! Convert a stream of Kubernetes resources to one file per kind and version.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rscue_core::rawarg;
use rscue_loader::import_path::is_valid_cue_package_ident;
use rscue_stdlib::{json_fmt::marshal_json, yaml::parse_yaml_documents};
use serde::Deserialize;
use serde_json::Value;

use super::{CliContext, CliError, generated, plain, schema, sources};
use crate::args::GetCrdArgs;
use crate::commands::rewrite;
use crate::error::path_error;

#[derive(Deserialize)]
struct Spec {
    group: String,
    scope: Scope,
    names: Names,
    versions: Vec<Version>,
}

#[derive(Deserialize)]
enum Scope {
    Namespaced,
    Cluster,
}

#[derive(Deserialize)]
struct Names {
    kind: String,
    #[serde(rename = "plural")]
    _plural: String,
    singular: String,
}

#[derive(Deserialize)]
struct Version {
    name: String,
    schema: Schema,
}

#[derive(Deserialize)]
struct Schema {
    #[serde(rename = "openAPIV3Schema")]
    data: Value,
}

pub(super) fn run(ctx: &mut CliContext<'_>, args: &GetCrdArgs) -> Result<i32, CliError> {
    let language = sources::fallback_version(args.language_version.as_deref())?;
    let filter = args.group.as_deref().filter(|g| !g.is_empty());
    let Inputs { specs, paths } = read_files(&ctx.work_dir, &args.files)?;
    if filter.is_none() {
        let groups: BTreeSet<_> = specs.iter().map(|s| s.group.as_str()).collect();
        if groups.len() > 1 {
            return Err(plain(format!(
                "multiple CRD groups found: {}",
                groups.into_iter().collect::<Vec<_>>().join(" ")
            )));
        }
    }
    let mut files = BTreeMap::new();
    for spec in specs {
        if filter.is_some_and(|g| g != spec.group) {
            continue;
        }
        let Names { kind, singular, .. } = spec.names;
        if !is_valid_cue_package_ident(&kind) || kind.starts_with('_') {
            return Err(plain(format!("invalid CRD kind {kind:?}")));
        }
        // Both path components come from the input document. A singular
        // resource name is a DNS label, and a version is a package name.
        if singular.is_empty()
            || singular.starts_with('-')
            || singular.ends_with('-')
            || !singular
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(plain(format!("invalid CRD singular name {singular:?}")));
        }
        for version in spec.versions {
            if !is_valid_cue_package_ident(&version.name) || version.name.starts_with('_') {
                return Err(plain(format!("invalid CRD version {:?}", version.name)));
            }
            let file = PathBuf::from(&version.name).join(format!("{singular}.cue"));
            let text = schema::crd(
                &spec.group,
                &version.name,
                &kind,
                matches!(spec.scope, Scope::Namespaced),
                &version.schema.data,
                &language,
            )?;
            if files.insert(file.clone(), text).is_some() {
                return Err(plain(format!("multiple CRDs generate {}", file.display())));
            }
        }
    }
    // Validate all destinations before replacing any generated files.
    for file in files.keys() {
        let path = ctx.work_dir.join(file);
        generated::prepare(&ctx.work_dir, &path)?;
        match path.symlink_metadata() {
            Ok(m) if !m.is_file() || m.permissions().readonly() => {
                return Err(plain(format!("cannot replace {}", file.display())));
            }
            Ok(_) => {
                let resolved = path
                    .canonicalize()
                    .map_err(|e| path_error("resolve", file, e))?;
                if paths.contains(&resolved) {
                    return Err(plain(format!("cannot replace input {}", file.display())));
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(path_error("stat", file, e));
            }
            _ => {}
        }
    }
    for (path, text) in files {
        ctx.stderr
            .write_str(&format!("writing {}\n", path.display()))?;
        sources::write_output(ctx, Some(&path), true, text.as_bytes())?;
    }
    Ok(0)
}

#[derive(Default)]
struct Inputs {
    specs: Vec<Spec>,
    paths: BTreeSet<PathBuf>,
}

fn read_files(cwd: &Path, args: &[String]) -> Result<Inputs, CliError> {
    let mut inputs = Inputs::default();
    let mut mode = None;
    let mut seen = false;
    let mut pending = false;
    for arg in args {
        let mut name = arg.as_str();
        if let Some((qualifier, rest)) = name.split_once(':')
            && matches!(qualifier, "yaml" | "json" | "jsonl")
        {
            mode = Some(qualifier);
            name = rest;
            pending = true;
            if name.is_empty() {
                continue;
            }
        }
        let path = if name == "-" {
            PathBuf::from("-")
        } else {
            cwd.join(rawarg::path(name))
        };
        let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let encoding = mode.unwrap_or(extension);
        if !matches!(
            encoding,
            "yaml" | "yml" | "json" | "jsonl" | "ldjson" | "ndjson"
        ) {
            if extension.is_empty() {
                return Err(plain("input must be individual files not packages"));
            }
            return Err(plain(format!("unknown file extension .{extension}")));
        }
        let input = rewrite::input(&path)?;
        if name != "-" {
            inputs.paths.insert(
                path.canonicalize()
                    .map_err(|e| path_error("resolve", &path, e))?,
            );
        }
        let text = input.text();
        match encoding {
            "yaml" | "yml" => {
                for value in parse_yaml_documents(text.as_bytes())
                    .map_err(|err| yaml_error(name, &text, &err.to_string()))?
                {
                    let json = marshal_json(&value).map_err(plain)?;
                    let doc = serde_json::from_str(&json).map_err(plain)?;
                    collect(doc, &mut inputs.specs)?;
                }
            }
            _ => {
                for doc in serde_json::Deserializer::from_str(&text).into_iter::<Value>() {
                    collect(
                        doc.map_err(|e| plain(format!("{name}: {e}")))?,
                        &mut inputs.specs,
                    )?;
                }
            }
        }
        seen = true;
        pending = false;
    }
    if !seen || pending {
        return Err(plain("must specify at least one file"));
    }
    Ok(inputs)
}

fn collect(doc: Value, specs: &mut Vec<Spec>) -> Result<(), CliError> {
    match doc {
        Value::Array(items) => {
            for item in items {
                collect(item, specs)?;
            }
        }
        Value::Object(mut obj) => {
            if obj
                .get("kind")
                .is_some_and(|v| v != "CustomResourceDefinition")
                || obj
                    .get("apiVersion")
                    .is_some_and(|v| v != "apiextensions.k8s.io/v1")
            {
                return Ok(());
            }
            if !obj.contains_key("kind") || !obj.contains_key("apiVersion") {
                return Err(plain("cannot decode CRD: missing kind or apiVersion"));
            }
            let spec = obj
                .remove("spec")
                .ok_or_else(|| plain("cannot decode CRD: missing spec"))?;
            specs.push(
                serde_json::from_value(spec)
                    .map_err(|e| plain(format!("cannot decode CRD: spec: {e}")))?,
            );
        }
        _ => {}
    }
    Ok(())
}

fn yaml_error(name: &str, text: &str, error: &str) -> CliError {
    if error.contains("unterminated flow") {
        return plain(format!(
            "{name}:{}: did not find expected node content",
            text.trim_end().lines().count().max(1)
        ));
    }
    plain(format!("{name}: {error}"))
}
