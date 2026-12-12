//! Plan language migrations before changing any files. Package loading is only
//! needed for explicit package arguments. Whole-module fixes must work even
//! when some import in the module cannot currently be resolved.
mod files;
mod syntax;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rscue_core::{FileId, InMemorySourceMap, Severity, VecDiagnosticSink};
use rscue_loader::{DefaultCueLoader, LoadOptions, PackageLoader, semver, syntax as diagnostic};
use rscue_parser::{AstArena, File, format::Options};

use super::mod_common::plain;
use super::rewrite::{self, Changes, Source};
use crate::error::CliError;
use crate::traits::CliContext;

const FEATURES: &[(&str, &str, Option<&str>)] = &[
    ("accepted_", "v0.13.0", Some("v0.15.0")),
    ("structcmp", "v0.14.0", Some("v0.15.0")),
    ("aliasv2", "v0.15.0", Some("v0.18.0")),
    ("explicitopen", "v0.15.0", Some("v0.18.0")),
    ("try", "v0.16.0", None),
    ("shortcircuit", "v0.17.0", None),
    ("openlists", "v0.18.0", None),
    ("functions", "v0.18.0", None),
];

pub(super) struct Plan<'a> {
    from: &'a str,
    target: &'a str,
    selected: Vec<&'static str>,
    options: Options,
}

impl<'a> Plan<'a> {
    pub fn upgrade(from: &'a str, target: &'a str) -> Self {
        let selected = FEATURES
            .iter()
            .filter_map(|&(name, preview, stable)| {
                (matches!(name, "aliasv2" | "explicitopen")
                    && stable.is_some_and(|v| semver::compare(from, v).is_lt())
                    && semver::compare(target, preview).is_ge())
                .then_some(name)
            })
            .collect();
        Self {
            from,
            target,
            selected,
            options: Options::default(),
        }
    }

    pub fn fix(version: &'a str, names: &[String], options: Options) -> Result<Self, CliError> {
        let mut selected = vec![];
        for requested in names {
            if requested == "all" {
                for &(name, first, stable) in FEATURES {
                    if semver::compare(version, first).is_ge()
                        && stable.is_none_or(|s| semver::compare(version, s).is_lt())
                    {
                        selected.push(name);
                    }
                }
                continue;
            }
            let Some(&(name, first, stable)) = FEATURES.iter().find(|(n, _, _)| n == requested)
            else {
                return Err(plain(format!("fix: unknown experiment {requested:?}")));
            };
            if semver::compare(version, first).is_lt() {
                return Err(plain(format!(
                    "fix: experiment {name:?} requires language version {first} or later, have {version}"
                )));
            }
            if let Some(since) = stable
                && semver::compare(version, since).is_ge()
            {
                return Err(plain(format!(
                    "fix: experiment {name:?} is already stable as of language version {since}; files at this version use it without an attribute"
                )));
            }
            selected.push(name);
        }
        let mut options = options;
        options.remove_list_commas &= semver::compare(version, "v0.17.0").is_ge();
        Ok(Self {
            from: version,
            target: version,
            selected,
            options,
        })
    }

    pub fn advice(&self) -> String {
        let names = self.selected.join(",");
        if names.is_empty() {
            "    fix the files above by hand, then run the upgrade again\n".to_owned()
        } else if semver::compare(self.from, "v0.15.0").is_lt() {
            format!(
                "    {} cannot carry @experiment attributes for {names}: fix the files above by hand, then run the upgrade again\n",
                self.from
            )
        } else {
            format!(
                "    to convert the other files now and stay at {}, then fix the files above by hand and run the upgrade again:\n        cue fix -f --exp={names}\n",
                self.from
            )
        }
    }

    fn stable(&self, name: &str) -> bool {
        FEATURES.iter().any(|&(feature, _, stable)| {
            feature == name
                && stable.is_some_and(|since| semver::compare(self.target, since).is_ge())
        })
    }

    pub fn prepare(
        &self,
        ctx: &mut CliContext<'_>,
        root: &Path,
        inputs: &[String],
    ) -> Result<Report, CliError> {
        let mut report = Report::default();
        let module = inputs.is_empty();
        let paths = if module {
            files::collect(root, &mut report)?
        } else {
            rewrite::targets(&ctx.work_dir, inputs, false)?
        };
        let mut parsed = vec![];
        let mut shadows = HashSet::new();
        let mut names = HashMap::<(PathBuf, String), syntax::Names>::new();
        for path in paths {
            let name = rewrite::display_path(&path, root).into_owned();
            let src = match rewrite::input(&path) {
                Ok(src) => src,
                Err(e) => {
                    report.fail(e.to_string());
                    continue;
                }
            };
            let (file, arena) = match parse_at(&src.text(), self.from) {
                Ok(ast) => ast,
                Err((line, col, message)) => {
                    if module {
                        report.skip(format!("{name}:{line}:{col}: skipped: {message}"));
                    } else {
                        report.fail(format!(
                            "{message}:\n    {}:{line}:{col}",
                            file_name(&src, &ctx.work_dir)
                        ));
                    }
                    continue;
                }
            };
            if !module
                && path != Path::new("-")
                && !arena.import_decls(file.imports).is_empty()
                && let Err(error) = check_imports(&ctx.work_dir, &path)
            {
                report.fail(error.to_string());
                continue;
            }
            let package = file
                .package
                .map(|p| arena.str(p.name.name))
                .unwrap_or("")
                .to_owned();
            let dir = path.parent().unwrap_or(Path::new(".")).to_owned();
            if syntax::shadows_self(&arena, &file) {
                shadows.insert((dir.clone(), package.clone()));
            }
            if self.selected.contains(&"aliasv2") {
                names
                    .entry((dir.clone(), package.clone()))
                    .or_default()
                    .collect(&arena, &file);
            }
            parsed.push(Parsed {
                name,
                src,
                file,
                arena,
                dir,
                package,
            });
        }
        for symbols in names.values_mut() {
            symbols.assign();
        }
        let empty = syntax::Names::default();
        for input in parsed {
            let shadow = input.dir.ancestors().any(|dir| {
                shadows.contains(&(dir.to_owned(), input.package.clone()))
                    || (dir == input.dir && shadows.contains(&(dir.to_owned(), String::new())))
            });
            let names = names
                .get(&(input.dir.clone(), input.package.clone()))
                .unwrap_or(&empty);
            match syntax::convert(self, &input, shadow, names) {
                Ok(next) if input.src.path == Path::new("-") => ctx.stdout.write_str(&next)?,
                Ok(next) => {
                    if self.from != self.target
                        && let Err((line, col, error)) = parse_at(&next, self.target)
                    {
                        report.fail(format!("{}:{line}:{col}: {error}", input.name));
                        continue;
                    }
                    if next.contains("TODO(cue-fix)") && !input.src.text().contains("TODO(cue-fix)")
                    {
                        report.review.push(input.name);
                    }
                    report.changes.add(input.src, next);
                }
                Err(e) => report.fail(format!("{}: {e}", input.name)),
            }
        }
        for message in &report.messages {
            ctx.stderr.write_str(&format!("{message}\n"))?;
        }
        Ok(report)
    }
}

struct Parsed {
    name: String,
    src: Source,
    file: File,
    arena: AstArena,
    dir: PathBuf,
    package: String,
}

fn parse_at(text: &str, version: &str) -> Result<(File, AstArena), (usize, usize, String)> {
    let mut diags = VecDiagnosticSink::new();
    let config = rscue_parser::ParserConfig {
        allow_prefix_alias: semver::compare(version, "v0.18.0").is_lt(),
        ..Default::default()
    };
    let ast = rscue_parser::parse_file_with_config(FileId::new(0), text, config, &mut diags);
    if let Some(d) = diags
        .diagnostics()
        .iter()
        .find(|d| d.severity == Severity::Error)
    {
        let (offset, message) = diagnostic::describe(text, d);
        let (line, col) = diagnostic::line_column(text, offset);
        return Err((line, col, message));
    }
    Ok(ast)
}

fn file_name(src: &Source, cwd: &Path) -> String {
    let name = rewrite::display_path(&src.path, cwd);
    if name == "-" || name.starts_with('.') || src.path.strip_prefix(cwd).is_err() {
        name.into_owned()
    } else {
        format!("./{name}")
    }
}

/// A rejected experiment should not hide a package's existing syntax errors.
pub(super) fn experiment_error(
    err: CliError,
    cwd: &Path,
    inputs: &[String],
    version: &str,
) -> CliError {
    if inputs.is_empty() {
        return err;
    }
    let mut message = err.to_string();
    if let Ok(files) = rewrite::targets(cwd, inputs, false) {
        for path in files {
            if path != Path::new("-")
                && let Ok(src) = Source::read(&path)
                && let Err((line, col, error)) = parse_at(&src.text(), version)
            {
                message.push_str(&format!(
                    "\n{error}:\n    {}:{line}:{col}",
                    file_name(&src, cwd)
                ));
            }
        }
    }
    plain(message)
}

fn check_imports(cwd: &Path, path: &Path) -> Result<(), CliError> {
    DefaultCueLoader::default().load_files(
        cwd,
        &[path],
        &LoadOptions::default(),
        &mut InMemorySourceMap::default(),
        &mut VecDiagnosticSink::new(),
    )?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Report {
    pub changes: Changes,
    pub failed: usize,
    pub skipped: usize,
    pub review: Vec<String>,
    messages: Vec<String>,
}

impl Report {
    fn fail(&mut self, message: String) {
        self.failed += 1;
        self.messages.push(message);
    }
    fn skip(&mut self, message: String) {
        self.skipped += 1;
        self.messages.push(message);
    }
}
