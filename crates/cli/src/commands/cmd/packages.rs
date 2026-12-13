//! Multi-package commands share a scope containing the union of the packages'
//! exported data. Keep each package's imports, definitions and comprehensions
//! in its original scope. Compile inherited tool files only once.
use std::collections::HashSet;
use std::fmt::Write;

use rscue_core::{OsFileSystem, SourceMap, ValueView};
use rscue_loader::LoadedFile;

use super::{Sources, plain};
use crate::commands::schema::{label, quoted};
use crate::error::CliError;
use crate::target::{DataFileSpec, materialized_to_cue_expr, parse_data_file};
use crate::traits::CliContext;

pub(super) fn merge(
    ctx: &mut CliContext<'_>,
    sources: &mut Sources,
    data: &[DataFileSpec],
) -> Result<usize, CliError> {
    let roots = sources.graph.roots.clone();
    let Some(&first) = roots.first() else {
        return Err(plain("no packages found"));
    };
    if !data.is_empty() {
        let packages = roots
            .iter()
            .copied()
            .filter(|&i| sources.graph.packages[i].import_path != "command-line-arguments")
            .collect::<Vec<_>>();
        if packages.len() > 1 {
            return Err(plain(format!(
                "too many packages defined ({}) in combination with files",
                packages.len()
            )));
        }
        let base = packages.first().copied().unwrap_or(first);
        for spec in data {
            for doc in parse_data_file(&ctx.work_dir, spec, &OsFileSystem)? {
                let file_id = sources
                    .map
                    .add_file(doc.display_name(), materialized_to_cue_expr(&doc.value));
                sources.graph.packages[base].files.push(LoadedFile {
                    file_id,
                    path: doc.path,
                    header: Default::default(),
                });
            }
        }
    }
    if roots.len() == 1 {
        return Ok(first);
    }

    let mut scope = sources.graph.packages[first].clone();
    scope.files.clear();
    scope.import_path = "<workflow>".into();
    let mut seen = HashSet::new();
    for &i in &roots {
        let pkg = &mut sources.graph.packages[i];
        pkg.files.retain(|file| {
            if !file
                .path
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(b"_tool.cue")
            {
                return true;
            }
            if seen.insert(file.path.clone()) {
                scope.files.push(file.clone());
            }
            false
        });
        scope
            .stdlib_imports
            .extend(pkg.stdlib_imports.iter().cloned());
        scope
            .resolved_import_map
            .extend(pkg.resolved_import_map.clone());
    }
    // Keep references to the original values rather than serializing them.
    // For example a list comprehension in a package runs before the merge,
    // while the same comprehension in a tool runs on the merged data.
    let evaluated = sources.evaluate(ctx, &[])?;
    for (i, (_, root)) in roots.into_iter().zip(evaluated.roots) {
        let alias = format!("workflowRoot{i}");
        let name = format!("workflow.internal/root{i}");
        let mut text = format!("import {alias} {}\n", quoted(&name));
        for n in 0..root.struct_len() {
            let (field, _) = root.struct_field_ref(n).expect("valid root field");
            if field.is_hidden {
                continue;
            }
            let mark = if field.is_required {
                "!"
            } else if field.is_optional {
                "?"
            } else {
                ""
            };
            let key = if field.is_definition {
                field.label.clone()
            } else {
                label(&field.label)
            };
            writeln!(text, "{key}{mark}: {alias}.{key}").unwrap();
        }
        scope.resolved_import_map.insert(name.clone(), name.clone());
        sources.graph.by_key.insert(name.clone(), i);
        let file_id = sources.map.add_file(name.clone(), text);
        scope.files.push(LoadedFile {
            file_id,
            path: name.into(),
            header: Default::default(),
        });
    }
    let id = sources.graph.packages.len();
    sources.graph.packages.push(scope);
    sources.graph.roots = vec![id];
    Ok(id)
}
