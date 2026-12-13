//! Import data, preserving input record boundaries, order and numeric precision.
mod input;
mod literal;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use rscue_core::MaterializedValue as Value;
use rscue_parser::format::{Options, format_source};
use rscue_stdlib::json_fmt::unmarshal_json;

use super::{
    mod_common::plain,
    placement::{self, Placement},
    rewrite, schema, sources,
};
use crate::args::ImportArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};
use input::Input;
use literal::Literals;

pub struct ImportCommand(pub ImportArgs);

impl CliCommand for ImportCommand {
    fn name(&self) -> &'static str {
        "import"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        let flags = &args.data;
        sources::fallback_version(flags.language_version.as_deref())?;
        if !flags.schemas.is_empty() {
            return Err(plain(
                "cannot combine --schema flag with flag \"path\", \"list\", or \"files\"",
            ));
        }
        if let Some(pkg) = &flags.package
            && !rscue_loader::import_path::is_valid_cue_package_ident(pkg)
        {
            return Err(plain(format!("invalid package name {pkg:?}")));
        }
        let inputs = input::discover(&ctx.work_dir, args)?;
        if inputs.iter().any(|input| input.mode == "proto") {
            if inputs.iter().any(|input| input.mode != "proto") {
                return Err(plain("cannot combine Protocol Buffers and data imports"));
            }
            let files = inputs.into_iter().map(|i| i.path).collect::<Vec<_>>();
            return super::proto::import(ctx, args, &files);
        }
        let paths = Placement::new(&flags.placement)?;
        let mut out = BTreeMap::<PathBuf, String>::new();
        for input in inputs {
            let chunks = convert(&input, args, &paths)?;
            for (i, chunk) in chunks.into_iter().enumerate() {
                let name = output_name(&input.path, flags.outfile.as_deref(), i)?;
                if name != Path::new("-") && out.contains_key(&name) {
                    return Err(plain(format!(
                        "multiple inputs would overwrite {}",
                        name.display()
                    )));
                }
                if name != Path::new("-") && ctx.work_dir.join(&name) == input.path {
                    return Err(plain(format!(
                        "input and output are the same file: {}",
                        name.display()
                    )));
                }
                out.entry(name).or_default().push_str(&chunk);
            }
        }
        for (name, chunk) in out {
            let display = rewrite::display_path(&name, &ctx.work_dir);
            if args.dry_run {
                ctx.stderr
                    .write_str(&format!("importing into {display}\n"))?;
                continue;
            }
            if name != Path::new("-")
                && !flags.force
                && ctx.work_dir.join(&name).symlink_metadata().is_ok()
            {
                ctx.stderr.write_str(&format!(
                    "Skipping file {display:?}: already exists.\nUse -f to override.\n"
                ))?;
                continue;
            }
            sources::write_output(ctx, Some(&name), flags.force, chunk.as_bytes())?;
        }
        Ok(0)
    }
}

fn output_name(input: &Path, requested: Option<&Path>, i: usize) -> Result<PathBuf, CliError> {
    let path = match requested {
        Some(p) => p
            .to_str()
            .and_then(|s| s.strip_prefix("cue:"))
            .map(PathBuf::from)
            .unwrap_or_else(|| p.to_owned()),
        None if input == Path::new("-") => PathBuf::from("-"),
        None => input.with_extension("cue"),
    };
    if i == 0 || path == Path::new("-") {
        return Ok(path);
    }
    let mut stem = path
        .file_stem()
        .ok_or_else(|| plain("invalid output path"))?
        .to_owned();
    stem.push(format!("-{i}"));
    if let Some(ext) = path.extension() {
        stem.push(".");
        stem.push(ext);
    }
    Ok(path.with_file_name(stem))
}

fn convert(input: &Input, args: &ImportArgs, paths: &Placement) -> Result<Vec<String>, CliError> {
    let source = rewrite::input(&input.path)?;
    let name = input.path.to_string_lossy();
    let flags = &args.data;
    if input.mode == "auto"
        || input.mode.starts_with("jsonschema")
        || input.mode.starts_with("openapi")
    {
        let mut mode = if input.mode == "auto" {
            String::new()
        } else {
            input.mode.clone()
        };
        if input.path.extension().is_some_and(|s| s == "cue") && !mode.contains("+cue") {
            mode.push_str("+cue");
        }
        if let Some(schema) = schema::read_schema(&source.text(), &name, &mode, input.is_yaml())? {
            let explicit = mode.split('+').any(|f| f == "openOnlyWhenExplicit");
            let mut placed = flags.clone();
            placed.placement.paths.clear();
            if !flags.placement.paths.is_empty() {
                let cue = schema::import(std::slice::from_ref(&schema), &placed, explicit)?;
                let data = unmarshal_json(schema.0.to_string().as_bytes()).map_err(plain)?;
                placed.placement.paths = paths.labels(&input.path, 0, 1, &data, Some(&cue))?;
            }
            return Ok(vec![schema::import(&[schema], &placed, explicit)?]);
        }
    }
    let docs = input.documents(&source.bytes)?;
    if docs.len() > 1 && !args.files && !flags.placement.list && flags.placement.paths.is_empty() {
        return Err(plain(format!(
            "path, list, or files flag needed to handle multiple objects in file {name}"
        )));
    }
    let mut records = Vec::new();
    let count = docs.len();
    for (index, value) in docs.into_iter().enumerate() {
        if let Some(record) = paths.record(&input.path, index, count, value)? {
            records.push(record);
        }
    }
    let render = |records: &[_], yaml| {
        render(
            records,
            flags.placement.list,
            flags.package.as_deref(),
            args.recursive,
            yaml,
        )
    };
    let yaml = input.is_yaml().then(|| source.text());
    if input.mode == "toml" && !flags.placement.list {
        let mut tables = Vec::new();
        for (mut labels, value) in records {
            toml_tables(value, &mut labels, &mut tables);
        }
        return Ok(vec![render(&tables, None)?]);
    }
    if args.files {
        records
            .iter()
            .map(|r| render(std::slice::from_ref(r), yaml.as_deref()))
            .collect()
    } else {
        Ok(vec![render(&records, yaml.as_deref())?])
    }
}

/// A table header starts another declaration at its full path. Keep
/// array-of-table elements together and preserve explicitly empty tables.
fn toml_tables(value: Value, labels: &mut Vec<String>, tables: &mut Vec<(Vec<String>, Value)>) {
    let Value::Struct(mut table) = value else {
        tables.push((labels.clone(), value));
        return;
    };
    let mut children = Vec::new();
    let mut fields = rscue_core::MaterializedStruct::new();
    for (key, (info, child)) in table.fields.drain(..) {
        if matches!(child, Value::Struct(_)) {
            children.push((key, child));
        } else {
            fields.fields.insert(key, (info, child));
        }
    }
    if !fields.fields.is_empty() || children.is_empty() {
        tables.push((labels.clone(), Value::Struct(fields)));
    }
    for (key, child) in children {
        labels.push(schema::label(&key));
        toml_tables(child, labels, tables);
        labels.pop();
    }
}

pub(super) fn render(
    records: &[(Vec<String>, Value)],
    list: bool,
    package: Option<&str>,
    recursive: bool,
    yaml: Option<&str>,
) -> Result<String, CliError> {
    let mut literals = Literals::new(recursive, yaml);
    let mut declarations = Vec::new();
    if list {
        let mut order = Vec::<(&[String], Vec<String>)>::new();
        let mut groups = HashMap::new();
        for (labels, doc) in records {
            let i = *groups.entry(labels).or_insert_with(|| {
                order.push((labels, Vec::new()));
                order.len() - 1
            });
            order[i].1.push(literals.render(doc, false, false));
        }
        for (labels, items) in order {
            let suffix = if items.iter().any(|value| value.starts_with("//")) {
                ",\n]"
            } else {
                "]"
            };
            declarations.push(placement::wrap(
                labels,
                &format!("[{}{suffix}", items.join(", ")),
            ));
        }
        if records.is_empty() {
            declarations.push("[]".into());
        }
    } else {
        for (labels, doc) in records {
            let cue = literals.render(doc, labels.is_empty(), !labels.is_empty());
            declarations.push(placement::wrap(labels, &cue));
        }
    }
    let header = literals.preamble(package);
    // Data imports use the simplified field chains of the CUE encoder,
    // including when a YAML line comment separates two labels.
    format_source(
        &format!("{header}{}", declarations.join("\n")),
        Options {
            simplify: true,
            ..Options::default()
        },
    )
    .map_err(|d| plain(format!("cannot format CUE: {}", d[0].message)))
}
