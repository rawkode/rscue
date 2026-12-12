//! Rename a module and rewrite only import paths belonging to its old major version.

use rscue_core::OsFileSystem;
use rscue_loader::{CueModFileParser, MODULE_FILE, ModFileParser, module, semver};
use rscue_parser::unquote_string;

use super::mod_common::plain;
use super::module_root::find_module_root;
use super::rewrite::{self, Changes, Source};
use crate::args::ModRenameArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct ModRenameCommand(pub ModRenameArgs);

impl CliCommand for ModRenameCommand {
    fn name(&self) -> &'static str {
        "mod rename"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let root = find_module_root(&OsFileSystem, &ctx.work_dir)?;
        let module = Source::read(&root.join(MODULE_FILE))?;
        let mut file = CueModFileParser.parse_non_strict(&module.path, &module.text())?;
        let new_name = &self.0.module;
        if file.module == *new_name {
            return Ok(0);
        }
        let rename = Rename {
            from: split_module(&file.module)?,
            to: split_module(new_name)?,
        };
        let mut changes = Changes::default();
        for path in rewrite::module_files(&root)? {
            let source = Source::read(&path)?;
            if let Some(next) = rename.rewrite(&source)? {
                changes.add(source, next);
            }
        }
        file.set_module(new_name);
        changes.add(module, file.format_checked()?);
        changes.write()?;
        Ok(0)
    }
}

fn split_module(name: &str) -> Result<(&str, &str), CliError> {
    let (path, major, explicit) = module::split_package_version(name);
    let quoted = module::go_quote(name, '"');
    if explicit {
        if !semver::is_major(major) {
            return Err(plain(format!(
                "module path {quoted} should contain the major version only"
            )));
        }
        module::check_path(path)
            .map_err(|e| plain(format!("invalid module path {quoted}: {e}")))?;
        Ok((path, major))
    } else {
        module::check_path_without_version(path)
            .map_err(|e| plain(format!("invalid module path {quoted}: {e}")))?;
        Ok((path, "v0"))
    }
}

struct Rename<'a> {
    from: (&'a str, &'a str),
    to: (&'a str, &'a str),
}

impl Rename<'_> {
    fn rewrite(&self, source: &Source) -> Result<Option<String>, CliError> {
        let (file, arena) = source.parse()?;
        let mut edits = vec![];
        for &decl in arena.import_decls(file.imports) {
            for &id in arena.import_specs(arena.import_decl(decl).specs) {
                let spec = arena.import_spec(id);
                let raw = unquote_string(arena.str(spec.raw_path)).map_err(plain)?;
                let mut import = module::parse_import_path(&raw);
                let Some(suffix) = import.path.strip_prefix(self.from.0) else {
                    continue;
                };
                if !suffix.is_empty() && !suffix.starts_with('/') {
                    continue;
                }
                if import.qualifier.is_empty() {
                    return Err(plain(format!(
                        "import path {raw:?} has no implied package qualifier"
                    )));
                }
                if !import.version.is_empty() {
                    if import.version != self.from.1 {
                        continue;
                    }
                    import.version = self.to.1;
                }
                let path = format!("{}{suffix}", self.to.0);
                import.path = &path;
                // Preserve the original package identifier even when the root basename changes.
                import.explicit_qualifier = false;
                edits.push((spec.path_span, module::go_quote(&import.to_string(), '"')));
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }
        rewrite::apply(&source.text(), edits).map(Some)
    }
}
