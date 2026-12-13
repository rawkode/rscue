//! Go declarations are translated one source file at a time. Resolve type
//! aliases in the defining file, then add imports to the using file.
mod constants;
mod fields;
mod types;

use super::discover::{Graph, Package};
use super::{CliError, Options, plain, schema, unquote};
use constants::Constants;
use gosyn::ast::{Comment, Declaration, Expression as Expr, File};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use types::{identifier, spelling};

struct Emitter<'a> {
    graph: &'a Graph,
    package: &'a Package,
    options: &'a Options<'a>,
    imports: BTreeMap<String, String>,
    kubernetes: bool,
    parameters: BTreeMap<String, String>,
    constants: Constants,
    shadowed: BTreeSet<String>,
}

pub(super) fn generate(
    graph: &Graph,
    package: &Package,
    options: &Options<'_>,
) -> Result<Vec<(PathBuf, String)>, CliError> {
    let mut emitter = Emitter {
        graph,
        package,
        options,
        imports: BTreeMap::new(),
        kubernetes: package
            .files
            .iter()
            .flat_map(|f| &f.comments)
            .any(|c| c.text.contains("+k8s:openapi-gen=true")),
        parameters: BTreeMap::new(),
        constants: Constants::collect(package, options),
        shadowed: BTreeSet::new(),
    };
    let mut files = vec![];
    let mut combined = vec![];
    let mut errors = vec![];
    for file in &package.files {
        let mut parts = vec![];
        for declaration in &file.decl {
            match declaration {
                Declaration::Type(decl) => {
                    for spec in &decl.specs {
                        let name = &spec.name.name;
                        if name == "_" || options.omitted(package, name) {
                            continue;
                        }
                        let mut doc = comments(&spec.docs);
                        if doc.is_empty() {
                            doc = comments(&decl.docs);
                        }
                        emitter.parameters.clear();
                        for param in &spec.params.list {
                            let ty = emitter
                                .ty(package, file, &param.typ, 0)?
                                .unwrap_or_else(|| "_".into());
                            for name in &param.name {
                                emitter.parameters.insert(name.name.clone(), ty.clone());
                            }
                        }
                        let value = if let Some(codec) = emitter.encoding(package, name, 0) {
                            codec.to_owned()
                        } else if let Expr::TypeStruct(st) = &spec.typ {
                            let Some(value) = emitter.structure(package, file, st, true, 0)? else {
                                continue;
                            };
                            value
                        } else {
                            let Some(value) = emitter.ty(package, file, &spec.typ, 0)? else {
                                continue;
                            };
                            if matches!(&spec.typ, Expr::TypeMap(_)) {
                                value[1..value.len() - 1].to_owned()
                            } else {
                                value
                            }
                        };
                        let mut text = format!("{doc}{}: {value}", definition(name));
                        emitter.constants.append_enum(name, &mut text);
                        parts.push(text);
                    }
                }
                Declaration::Const(decl) => {
                    let mut entries = vec![];
                    for spec in &decl.specs {
                        for ident in &spec.name {
                            if let Some(value) = emitter.constants.get(&ident.name) {
                                if !entries.is_empty() && !spec.docs.is_empty() {
                                    entries.push(String::new());
                                }
                                entries.push(format!(
                                    "{}{}: {value}",
                                    if decl.pos1.is_some() {
                                        comments(&spec.docs)
                                    } else {
                                        String::new()
                                    },
                                    definition(&ident.name)
                                ));
                            }
                        }
                    }
                    if !entries.is_empty() {
                        let entries = entries.join("\n");
                        if let Some(last) = parts.last_mut()
                            && last.contains("\n#values_")
                            && last
                                .lines()
                                .last()
                                .is_some_and(|line| line.starts_with("#values_"))
                        {
                            last.push('\n');
                            last.push_str(&entries);
                        } else {
                            parts.push(entries);
                        }
                    }
                }
                Declaration::Variable(decl) => {
                    for spec in &decl.specs {
                        if let Some(Expr::Ident(ty)) = &spec.typ {
                            for v in &spec.values {
                                if let Expr::BasicLit(lit) = v
                                    && lit.value.starts_with(['"', '\x60'])
                                    && is_numeric(&ty.name)
                                {
                                    let text = std::fs::read_to_string(&file.path)?;
                                    let prefix = text.chars().take(lit.pos).collect::<String>();
                                    let line = prefix.lines().count();
                                    let col =
                                        prefix.rsplit('\n').next().unwrap_or_default().len() + 1;
                                    errors.push(format!("{}:{line}:{col}: cannot use {} (untyped string constant) as {} value in variable declaration",file.path.display(),lit.value,ty.name));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if parts.is_empty() {
            continue;
        }
        if options.args.outfile.is_some() {
            combined.extend(parts);
            continue;
        }
        let mut stem = file.path.file_stem().unwrap_or_default().to_owned();
        stem.push("_go_gen.cue");
        files.push((PathBuf::from(stem), emitter.finish(file, parts)?));
    }
    if !errors.is_empty() {
        return Err(plain(errors.join("\n")));
    }
    if !combined.is_empty() {
        files.push((PathBuf::new(), emitter.finish(&package.files[0], combined)?));
    }
    if !package.local && options.args.outfile.is_none() {
        for entry in std::fs::read_dir(&package.dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension().is_none_or(|e| e != "cue") {
                continue;
            }
            let source = std::fs::read_to_string(&path)?;
            let mut diagnostics = rscue_core::VecDiagnosticSink::new();
            let (ast, arena) =
                rscue_parser::parse_file(rscue_core::FileId::new(0), &source, &mut diagnostics);
            if !diagnostics.diagnostics().is_empty()
                || ast
                    .package
                    .is_none_or(|p| arena.str(p.name.name) != package.name)
            {
                continue;
            }
            let mut name = path.file_stem().unwrap_or_default().to_owned();
            name.push("_gen.cue");
            files.push((
                PathBuf::from(name),
                format!("{}{}", options.header(package, graph), source),
            ));
        }
    }
    Ok(files)
}

impl<'a> Emitter<'a> {
    fn finish(&mut self, file: &File, parts: Vec<String>) -> Result<String, CliError> {
        let mut out = self.options.header(self.package, self.graph);
        out.push_str(&comments(&file.docs));
        out.push_str("package ");
        out.push_str(
            self.options
                .args
                .package
                .as_deref()
                .unwrap_or(&self.package.name),
        );
        out.push_str("\n\n");
        let mut imports = std::mem::take(&mut self.imports)
            .into_iter()
            .collect::<Vec<_>>();
        imports.sort_by_key(|(key, _)| key.contains('.'));
        if let [(_, one)] = &imports[..] {
            out.push_str(&format!("import {one}\n\n"));
        } else if !imports.is_empty() {
            out.push_str("import (\n");
            for (_, item) in imports {
                out.push_str(&item);
                out.push('\n');
            }
            out.push_str(")\n\n");
        }
        out.push_str(&parts.join("\n\n"));
        schema::format(&out).map_err(|e| plain(format!("{}: {e}", file.path.display())))
    }
}

fn definition(name: &str) -> String {
    if name.starts_with(char::is_uppercase) {
        format!("#{name}")
    } else {
        format!("_#{name}")
    }
}

fn is_numeric(name: &str) -> bool {
    matches!(
        name,
        "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "float32"
            | "float64"
            | "byte"
            | "rune"
    )
}

fn comments(comments: &[Rc<Comment>]) -> String {
    let mut lines = Vec::new();
    for c in comments {
        let raw = c
            .text
            .strip_prefix("//")
            .or_else(|| c.text.strip_prefix("/*").and_then(|s| s.strip_suffix("*/")))
            .unwrap_or(&c.text);
        if raw.split_once(':').is_some_and(|(prefix, _)| {
            !prefix.is_empty()
                && prefix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
        }) {
            continue;
        }
        if c.text.starts_with("//") {
            if !raw.trim().is_empty() || !lines.is_empty() {
                lines.push(raw.trim_end().to_owned());
            }
        } else {
            let prefix = raw
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start().len())
                .min()
                .unwrap_or(0);
            for line in raw.lines() {
                if line.trim().is_empty() {
                    if !lines.is_empty() {
                        lines.push(String::new());
                    }
                } else {
                    lines.push(format!(
                        " {}",
                        line.get(prefix..).unwrap_or(line).trim_end()
                    ));
                }
            }
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.into_iter().map(|s| format!("//{s}\n")).collect()
}
