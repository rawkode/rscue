//! Load protobuf imports from explicit search paths and emit CUE from typed
//! descriptors. The parser operates on source text and needs no protoc binary.
mod emit;

use super::{generated, mod_common::plain, module_root, rewrite, sources};
use crate::args::{ConversionArgs, ImportArgs};
use crate::error::CliError;
use crate::traits::CliContext;
use prost_types::FileDescriptorProto;
use rscue_core::{OsFileSystem, rawarg};
use rscue_loader::{CueModFileParser, clean_path, import_path::is_valid_cue_package_ident};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

struct File {
    descriptor: FileDescriptorProto,
    package: String,
    import: String,
    deps: Vec<PathBuf>,
}

fn parse(path: &Path) -> Result<FileDescriptorProto, CliError> {
    let source = rewrite::input(path)?;
    let name = path.to_string_lossy();
    let text = source.text();
    protox_parse::parse(&name, &text)
        .or_else(|error| {
            // The CUE converter accepts a newline after a go_package assignment.
            // Keep line numbers and comments intact when reading those files.
            let mut repaired = String::new();
            for line in text.lines() {
                repaired.push_str(line);
                if line
                    .trim_start()
                    .strip_prefix("option ")
                    .is_some_and(|rest| {
                        rest.trim_start().starts_with("go_package")
                            && rest.trim_end().ends_with('"')
                    })
                {
                    repaired.push(';');
                }
                repaired.push('\n');
            }
            if repaired.trim_end() == text.trim_end() {
                return Err(error);
            }
            protox_parse::parse(&name, &repaired)
        })
        .map_err(|e| plain(format!("{name}: {e}")))
}

fn package(
    file: &FileDescriptorProto,
    override_name: Option<&str>,
) -> Result<(String, String), CliError> {
    let go = file
        .options
        .as_ref()
        .and_then(|opts| {
            opts.go_package.as_deref().or_else(|| {
                opts.uninterpreted_option
                    .iter()
                    .find(|o| o.name.len() == 1 && o.name[0].name_part == "go_package")
                    .and_then(|o| std::str::from_utf8(o.string_value.as_deref()?).ok())
            })
        })
        .unwrap_or_default();
    let (path, short) = go
        .split_once(';')
        .unwrap_or((go, go.rsplit('/').next().unwrap_or_default()));
    let base = file.package().rsplit('.').next().unwrap_or_default();
    let pkg = override_name.unwrap_or(if short.is_empty() { base } else { short });
    if !is_valid_cue_package_ident(pkg) {
        return Err(plain(format!(
            "invalid protobuf package {pkg:?}, specify -p"
        )));
    }
    let import = if path.contains('/') {
        path.to_owned()
    } else if file.package().is_empty() {
        format!("googleapis.com/{pkg}")
    } else {
        format!("googleapis.com/{}", file.package().replace('.', "/"))
    };
    generated::relative(&import)?;
    Ok((pkg.to_owned(), import))
}

struct Graph {
    root: PathBuf,
    module: Option<String>,
    files: BTreeMap<PathBuf, File>,
}

impl Graph {
    fn load(cwd: &Path, inputs: &[PathBuf], flags: &ConversionArgs) -> Result<Self, CliError> {
        let module_root = module_root::find_module_root(&OsFileSystem, cwd).ok();
        let module = module_root
            .as_ref()
            .map(|dir| module_root::read_module_file(&OsFileSystem, &CueModFileParser, dir))
            .transpose()?
            .map(|m| m.base_module);
        let root = module_root.unwrap_or_else(|| cwd.to_owned());
        let mut search = vec![root.clone()];
        search.extend(flags.proto_paths.iter().map(|p| clean_path(&cwd.join(p))));
        let mut files = BTreeMap::new();
        let mut pending = inputs.to_vec();
        while let Some(path) = pending.pop() {
            if files.contains_key(&path) {
                continue;
            }
            let descriptor = parse(&path)?;
            let (package, import) = package(
                &descriptor,
                flags.package.as_deref().filter(|_| inputs.contains(&path)),
            )?;
            let mut deps = vec![];
            for name in &descriptor.dependency {
                let rel = generated::relative(name)?;
                if matches!(
                    name.strip_prefix("google/protobuf/"),
                    Some(
                        "any.proto"
                            | "duration.proto"
                            | "empty.proto"
                            | "struct.proto"
                            | "timestamp.proto"
                            | "wrappers.proto"
                            | "field_mask.proto"
                    )
                ) {
                    continue;
                }
                let found = search
                    .iter()
                    .map(|p| p.join(rel))
                    .find(|file| file.is_file())
                    .ok_or_else(|| {
                        plain(format!(
                            "{}: import {name:?} not found in search paths",
                            path.display()
                        ))
                    })?;
                deps.push(found.clone());
                pending.push(found);
            }
            files.insert(
                path,
                File {
                    descriptor,
                    package,
                    import,
                    deps,
                },
            );
        }
        // Reject cycles before converting any output. Walk iteratively so a
        // long dependency chain never consumes the process stack.
        let mut complete = BTreeSet::new();
        let mut active = BTreeSet::new();
        for first in files.keys() {
            let mut stack = vec![(first, false)];
            while let Some((path, leaving)) = stack.pop() {
                if leaving {
                    active.remove(path);
                    complete.insert(path);
                } else if !complete.contains(path) {
                    if !active.insert(path) {
                        return Err(plain(format!(
                            "protobuf import cycle involving {}",
                            path.display()
                        )));
                    }
                    stack.push((path, true));
                    stack.extend(files[path].deps.iter().map(|p| (p, false)));
                }
            }
        }
        Ok(Self {
            root,
            module,
            files,
        })
    }
}

pub(super) fn definition(
    cwd: &Path,
    inputs: &[String],
    flags: &ConversionArgs,
) -> Result<Option<String>, CliError> {
    if !inputs
        .iter()
        .any(|s| s.ends_with(".proto") || s.starts_with("proto:"))
    {
        return Ok(None);
    }
    let mut files = vec![];
    let mut mode = false;
    for name in inputs {
        if name == "proto:" {
            mode = true;
            continue;
        }
        if !mode && !name.ends_with(".proto") && !name.starts_with("proto:") {
            return Err(plain("cannot combine protobuf definitions and other files"));
        }
        let name = name.strip_prefix("proto:").unwrap_or(name);
        files.push(if name == "-" {
            PathBuf::from("-")
        } else {
            clean_path(&cwd.join(rawarg::path(name)))
        });
    }
    if files.is_empty() {
        return Err(plain("no protobuf input"));
    }
    let graph = Graph::load(cwd, &files, flags)?;
    let mut out = vec![];
    for path in files {
        out.push(emit::convert(&graph, &graph.files[&path], true, true)?);
    }
    Ok(Some(out.join("// ---\n")))
}

pub(super) fn import(
    ctx: &mut CliContext<'_>,
    args: &ImportArgs,
    inputs: &[PathBuf],
) -> Result<i32, CliError> {
    let flags = &args.data;
    let graph = Graph::load(&ctx.work_dir, inputs, flags)?;
    let explicit: BTreeSet<_> = inputs.iter().collect();
    let mut planned = BTreeMap::new();
    let json = flags.proto_enum.as_deref() == Some("json");
    for (path, file) in &graph.files {
        let direct = explicit.contains(path);
        if flags.outfile.is_some() && !direct {
            continue;
        }
        let local = direct
            || graph.module.as_ref().is_some_and(|m| {
                path.starts_with(&graph.root)
                    && (file.import == *m
                        || file
                            .import
                            .strip_prefix(m)
                            .is_some_and(|s| s.starts_with('/')))
            });
        let dest = if let Some(name) = &flags.outfile {
            name.clone()
        } else if path == Path::new("-") {
            PathBuf::from("-")
        } else {
            let mut name = path
                .file_stem()
                .ok_or_else(|| plain("missing protobuf file name"))?
                .to_owned();
            name.push("_proto_gen.cue");
            if local {
                path.with_file_name(name)
            } else {
                if graph.module.is_none() {
                    return Err(plain(
                        "a module root is required to import protobuf dependencies",
                    ));
                }
                generated::directory(&graph.root, &file.import)?.join(name)
            }
        };
        if dest != Path::new("-")
            && graph
                .files
                .contains_key(&clean_path(&ctx.work_dir.join(&dest)))
        {
            return Err(plain("cannot overwrite protobuf input"));
        }
        let body = emit::convert(&graph, file, false, json)?;
        let (content, _) = planned
            .entry(dest.clone())
            .or_insert((String::new(), !local));
        if !content.is_empty() {
            if dest != Path::new("-") {
                return Err(plain(format!(
                    "multiple inputs would overwrite {}",
                    dest.display()
                )));
            }
            content.push_str("// ---\n");
        }
        content.push_str(&body);
    }
    for (dest, (text, dependency)) in planned {
        let display = rewrite::display_path(&dest, &ctx.work_dir);
        if args.dry_run {
            ctx.stderr
                .write_str(&format!("importing into {display}\n"))?;
            continue;
        }
        let force = flags.force && (!dependency || args.recursive);
        if dependency {
            generated::prepare(&graph.root, &dest)?;
        }
        if dest != Path::new("-") && !force && ctx.work_dir.join(&dest).symlink_metadata().is_ok() {
            let option = if dependency { "-Rf" } else { "-f" };
            ctx.stderr.write_str(&format!(
                "Skipping file {display:?}: already exists.\nUse {option} to override.\n"
            ))?;
            continue;
        }
        sources::write_output(ctx, Some(&dest), force, text.as_bytes())?;
    }
    Ok(0)
}
