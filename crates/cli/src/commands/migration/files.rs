//! Module-wide migration includes generated and otherwise unreachable packages.
//! Directory links must never make the walk leave the requested module.
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::Report;
use crate::error::{CliError, path_error};

pub(super) fn collect(root: &Path, report: &mut Report) -> Result<Vec<PathBuf>, CliError> {
    let mut paths = Vec::new();
    let mut links = Vec::new();
    let mut pending = vec![root.to_owned()];
    let mut roots = vec![root.canonicalize()?];
    for tree in ["gen", "pkg", "usr"] {
        let dir = root.join("cue.mod").join(tree);
        if dir.try_exists()? {
            if dir.is_symlink() {
                links.push(dir);
            } else if dir.is_dir() {
                roots.push(dir.canonicalize()?);
                pending.push(dir);
            }
        }
    }
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| path_error("read", &dir, e))? {
            let entry = entry.map_err(|e| path_error("read", &dir, e))?;
            let name = entry.file_name();
            if name == "cue.mod" || name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| path_error("stat", &path, e))?;
            if kind.is_symlink() {
                links.push(path);
            } else if kind.is_dir() {
                if !path.join("cue.mod").try_exists()? {
                    pending.push(path);
                }
            } else if kind.is_file() && is_source(&path) {
                paths.push(path);
            }
        }
    }
    paths.sort();
    if links.is_empty() {
        return Ok(paths);
    }
    let covered = paths
        .iter()
        .map(fs::canonicalize)
        .collect::<Result<HashSet<_>, _>>()?;
    links.sort();
    for link in links {
        let name = link.strip_prefix(root).unwrap_or(&link).display();
        let target = match link.canonicalize() {
            Ok(target) => target,
            Err(e) => {
                if is_source(&link) {
                    report.skip(format!("{name}: skipped: {e}"));
                }
                continue;
            }
        };
        if target.is_dir() {
            report.fail(format!(
                "{name}: symbolic link to a directory is not followed"
            ));
        } else if is_source(&link) && !covered.contains(&target) {
            let reason = if !roots.iter().any(|p| target.starts_with(p)) {
                "to a file outside the module"
            } else if target
                .ancestors()
                .skip(1)
                .take_while(|p| !roots.contains(&p.to_path_buf()))
                .any(|dir| dir.join("cue.mod").exists())
            {
                "into a nested module"
            } else {
                "to a file outside the rewrite set"
            };
            report.fail(format!(
                "{name}: symbolic link {reason} is not written through"
            ));
        }
    }
    Ok(paths)
}

fn is_source(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "cue")
        && !path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"_"))
}
