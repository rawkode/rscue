//! Files generated in cue.mod/gen. The output directory is derived from the
//! imported package, so don't let imported names direct writes outside the tree.
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::mod_common::plain;
use crate::error::{CliError, path_error};

pub(super) fn relative(name: &str) -> Result<&Path, CliError> {
    if name.contains(['\\', ':', '\0']) || name.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(plain(format!("invalid import path {name:?}")));
    }
    Ok(Path::new(name))
}

pub(super) fn directory(root: &Path, name: &str) -> Result<PathBuf, CliError> {
    Ok(root.join("cue.mod/gen").join(relative(name)?))
}

/// Check every directory from the trusted module root, including cue.mod itself.
pub(super) fn prepare(root: &Path, file: &Path) -> Result<(), CliError> {
    let relative = file
        .parent()
        .and_then(|p| p.strip_prefix(root).ok())
        .ok_or_else(|| plain("generated file is outside the module"))?;
    let mut dir = root.to_owned();
    for part in relative.components() {
        let Component::Normal(part) = part else {
            return Err(plain("invalid directory for generated file"));
        };
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => (),
            Ok(_) => return Err(plain(format!("not a directory: {}", dir.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&dir).map_err(|e| path_error("create directory", &dir, e))?;
            }
            Err(e) => return Err(path_error("stat", &dir, e)),
        }
    }
    Ok(())
}
