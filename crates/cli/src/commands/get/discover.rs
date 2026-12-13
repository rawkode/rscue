//! Resolve the Go package graph. A Go toolchain can supply the build-selected
//! file list, including modules in the Go cache. Local and vendored modules
//! can also be converted on a machine without Go installed.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gosyn::ast::{Declaration, Expression, File, TypeSpec};
use rscue_loader::clean_path;
use serde::Deserialize;

use super::{CliError, generated, plain, unquote};
use crate::error::path_error;

pub(super) struct Package {
    pub path: String,
    pub name: String,
    pub dir: PathBuf,
    pub local: bool,
    pub files: Vec<File>,
    pub direct: bool,
}

impl Package {
    pub fn lookup(&self, name: &str) -> Option<(&File, &TypeSpec)> {
        self.files.iter().find_map(|file| {
            file.decl.iter().find_map(|d| {
                let Declaration::Type(t) = d else {
                    return None;
                };
                t.specs
                    .iter()
                    .find(|s| s.name.name == name)
                    .map(|s| (file, s))
            })
        })
    }

    pub fn methods<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.files
            .iter()
            .flat_map(|file| &file.decl)
            .filter_map(move |d| {
                let Declaration::Function(func) = d else {
                    return None;
                };
                let recv = &func.recv.as_ref()?.list.first()?.typ;
                let recv = match recv {
                    Expression::Star(star) => &*star.right,
                    Expression::TypePointer(ptr) => &*ptr.typ,
                    x => x,
                };
                let Expression::Ident(id) = recv else {
                    return None;
                };
                let method = func.name.name.as_str();
                // Methods with the same name but another signature aren't
                // recognized by the respective Go encoding interfaces.
                let inputs = &func.typ.params.list;
                let results = &func.typ.result.list;
                let encoding = match method {
                    "MarshalJSON" | "MarshalText" => {
                        inputs.is_empty()
                            && results.len() == 2
                            && matches!(results[0].typ, Expression::TypeSlice(_))
                    }
                    "UnmarshalJSON" | "UnmarshalText" | "UnmarshalYAML" | "MarshalJSONTo"
                    | "UnmarshalJSONFrom" => inputs.len() == 1 && results.len() == 1,
                    "MarshalYAML" => inputs.is_empty() && results.len() == 2,
                    _ => false,
                };
                (id.name == name && encoding).then_some(method)
            })
    }
}

pub(super) struct Graph {
    pub packages: BTreeMap<String, Package>,
    pub root: PathBuf,
    pub explicit_open: bool,
}

impl Graph {
    pub fn resolve<'a>(&'a self, file: &File, prefix: &str) -> Option<&'a Package> {
        file.imports.iter().find_map(|import| {
            let package = self.packages.get(unquote(&import.path.value).as_str())?;
            (import.name.as_ref().map_or(&package.name, |i| &i.name) == prefix).then_some(package)
        })
    }

    pub fn load(dir: &Path, args: &[String], fallback: &str) -> Result<Self, CliError> {
        let go_root = dir
            .ancestors()
            .find(|p| p.join("go.mod").is_file())
            .ok_or_else(|| {
                plain("go.mod file not found in current directory or any parent directory")
            })?;
        let root = dir
            .ancestors()
            .find(|p| p.join("cue.mod").is_dir())
            .unwrap_or(go_root)
            .to_owned();
        let language = if root.join("cue.mod/module.cue").exists() {
            super::module_root::read_module_file(
                &rscue_core::OsFileSystem,
                &rscue_loader::CueModFileParser,
                &root,
            )?
            .language
            .map(|v| v.version)
        } else {
            None
        };
        let explicit_open =
            rscue_loader::semver::compare(language.as_deref().unwrap_or(fallback), "v0.18.0")
                .is_ge();
        let mut graph = Self {
            root,
            explicit_open,
            packages: BTreeMap::new(),
        };
        let args = if args.is_empty() {
            &[".".to_owned()][..]
        } else {
            args
        };
        if let Some(bin) = go_binary() {
            graph.list(dir, go_root, &bin, args)?;
        } else {
            graph.local(dir, go_root, args)?;
        }
        if !graph.packages.values().any(|p| p.direct) {
            return Err(plain("no Go packages matched"));
        }
        Ok(graph)
    }

    fn list(
        &mut self,
        cwd: &Path,
        root: &Path,
        bin: &Path,
        args: &[String],
    ) -> Result<(), CliError> {
        // Metadata only. Leave go.mod, go.sum and build outputs untouched.
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd).args([
            "list",
            "-deps",
            "-e",
            "-json=Dir,ImportPath,GoFiles,CgoFiles,Standard,DepOnly,Error",
        ]);
        if !root.join("vendor/modules.txt").is_file() {
            cmd.arg("-mod=readonly");
        }
        let result = cmd
            .arg("--")
            .args(args)
            .output()
            .map_err(|e| path_error("run go list", bin, e))?;
        if !result.status.success() {
            return Err(plain(String::from_utf8_lossy(&result.stderr).trim()));
        }
        for item in serde_json::Deserializer::from_slice(&result.stdout).into_iter::<Info>() {
            let info = item.map_err(plain)?;
            if info.standard && info.dep_only {
                continue;
            }
            if info.go_files.is_empty() && info.cgo_files.is_empty() {
                if let Some(error) = info.error {
                    if error
                        .err
                        .starts_with("cannot find module providing package ")
                    {
                        return Err(plain(format!(
                            "no required module provides package {}",
                            info.import_path
                        )));
                    }
                    return Err(plain(error.err));
                }
                continue;
            }
            let files = info
                .go_files
                .into_iter()
                .chain(info.cgo_files)
                .map(|name| info.dir.join(name))
                .collect();
            let local = info.dir.starts_with(root) && !info.dir.starts_with(root.join("vendor"));
            self.insert(info.import_path, info.dir, files, local, !info.dep_only)?;
        }
        Ok(())
    }

    fn local(&mut self, cwd: &Path, root: &Path, args: &[String]) -> Result<(), CliError> {
        let module = read_module(root)?;
        let mut todo = vec![];
        for arg in args {
            let recurse = arg.ends_with("/...") || arg == "...";
            let name = if recurse {
                arg.strip_suffix("...").unwrap_or(arg)
            } else {
                arg
            };
            let dir = if name.is_empty() || name.starts_with('.') || Path::new(name).is_absolute() {
                clean_path(&cwd.join(name))
            } else {
                module.resolve(root, name.trim_end_matches('/'))?
            };
            let mut dirs = vec![dir];
            while let Some(dir) = dirs.pop() {
                let rel = dir
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"));
                let path = match rel.as_deref() {
                    Some("") => module.path.clone(),
                    Some(p) if p.starts_with("vendor/") => p[7..].into(),
                    Some(p) => format!("{}/{p}", module.path),
                    None => name.trim_end_matches('/').to_owned(),
                };
                if recurse {
                    for entry in entries(&dir)? {
                        if entry.file_type().is_ok_and(|t| t.is_dir())
                            && !entry.file_name().to_string_lossy().starts_with(['.', '_'])
                            && !matches!(
                                entry.file_name().to_str(),
                                Some("cue.mod" | "vendor" | "testdata")
                            )
                            && !entry.path().join("go.mod").exists()
                        {
                            dirs.push(entry.path());
                        }
                    }
                }
                todo.push((path, dir, true));
            }
        }
        let mut visited = BTreeSet::new();
        while let Some((path, dir, direct)) = todo.pop() {
            if !visited.insert(path.clone()) {
                if direct && let Some(p) = self.packages.get_mut(&path) {
                    p.direct = true;
                }
                continue;
            }
            let mut files = vec![];
            for entry in entries(&dir)? {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".go")
                    && !name.ends_with("_test.go")
                    && !name.starts_with(['.', '_'])
                    && entry.file_type().is_ok_and(|t| t.is_file())
                {
                    files.push(entry.path());
                }
            }
            if files.is_empty() {
                continue;
            }
            let local = dir.starts_with(root) && !dir.starts_with(root.join("vendor"));
            self.insert(path.clone(), dir, files, local, direct)?;
            for import in self.packages[&path].files.iter().flat_map(|f| &f.imports) {
                let dep = unquote(&import.path.value);
                if dep == "C"
                    || (!dep.split('/').next().unwrap_or("").contains('.')
                        && !dep.starts_with(&module.path))
                {
                    continue;
                }
                let dir = module.resolve(root, &dep)?;
                todo.push((dep, dir, false));
            }
        }
        Ok(())
    }

    fn insert(
        &mut self,
        path: String,
        dir: PathBuf,
        mut names: Vec<PathBuf>,
        local: bool,
        direct: bool,
    ) -> Result<(), CliError> {
        names.sort();
        let mut files = Vec::new();
        for src in names {
            let mut file =
                gosyn::parse_file(&src).map_err(|e| plain(format!("{}: {e}", src.display())))?;
            file.path = src;
            for d in &mut file.decl {
                if let Declaration::Type(decl) = d {
                    for spec in &mut decl.specs {
                        bind_field_comments(&mut spec.typ);
                    }
                }
            }
            files.push(file);
        }
        let name = files[0].pkg_name.name.clone();
        if files.iter().any(|f| f.pkg_name.name != name) {
            return Err(plain(format!("multiple Go packages in {}", dir.display())));
        }
        self.packages.insert(
            path.clone(),
            Package {
                path,
                name,
                dir,
                local,
                files,
                direct,
            },
        );
        Ok(())
    }
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>, CliError> {
    fs::read_dir(dir)
        .and_then(Iterator::collect)
        .map_err(|e| path_error("read directory", dir, e))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Info {
    dir: PathBuf,
    import_path: String,
    go_files: Vec<String>,
    cgo_files: Vec<String>,
    standard: bool,
    dep_only: bool,
    error: Option<GoError>,
}
#[derive(Deserialize)]
struct GoError {
    #[serde(rename = "Err")]
    err: String,
}

fn go_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RSCUE_GO_BIN") {
        return (!path.is_empty()).then(|| path.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        let bin = dir.join(format!("go{}", std::env::consts::EXE_SUFFIX));
        (dir.is_absolute()
            && bin.is_file()
            && dir
                .join(format!("gofmt{}", std::env::consts::EXE_SUFFIX))
                .is_file())
        .then_some(bin)
    })
}

struct Module {
    path: String,
    replacements: BTreeMap<String, PathBuf>,
}
impl Module {
    fn resolve(&self, root: &Path, name: &str) -> Result<PathBuf, CliError> {
        let rel = generated::relative(name)?;
        for (base, dir) in std::iter::once((self.path.as_str(), root)).chain(
            self.replacements
                .iter()
                .map(|(s, p)| (s.as_str(), p.as_path())),
        ) {
            if name == base {
                return Ok(dir.to_owned());
            }
            if let Some(suffix) = name.strip_prefix(base).and_then(|s| s.strip_prefix('/')) {
                return Ok(dir.join(suffix));
            }
        }
        let vendor = root.join("vendor").join(rel);
        if vendor.is_dir() {
            return Ok(vendor);
        }
        Err(plain(format!(
            "no required module provides package {name}; use a Go toolchain or vendor the dependency"
        )))
    }
}

fn read_module(root: &Path) -> Result<Module, CliError> {
    let file = root.join("go.mod");
    let text = fs::read_to_string(&file).map_err(|e| path_error("read", &file, e))?;
    let mut path = None;
    let mut replacements = BTreeMap::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("module") => path = words.next().map(unquote),
            Some(first) => {
                let from = if first == "replace" {
                    words.next().unwrap_or_default()
                } else {
                    first
                };
                if let Some((_, right)) = line.split_once("=>")
                    && let Some(name) = right.split_whitespace().next()
                {
                    let name = unquote(name);
                    if name.starts_with('.') || Path::new(&name).is_absolute() {
                        replacements.insert(unquote(from), clean_path(&root.join(name)));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Module {
        path: path.ok_or_else(|| plain("missing module declaration in go.mod"))?,
        replacements,
    })
}

// Parsing a nested type may attach an outer field's documentation to
// the first inner field. The opening brace separates their lexical scopes.
fn bind_field_comments(expr: &mut Expression) {
    let Expression::TypeStruct(st) = expr else {
        return;
    };
    for field in &mut st.fields {
        bind_field_comments(&mut field.typ);
        if let Expression::TypeStruct(nested) = &mut field.typ
            && let Some(first) = nested.fields.first_mut()
        {
            let before = first.comments.partition_point(|c| c.pos < nested.pos.0);
            field.comments.splice(..0, first.comments.drain(..before));
        }
    }
}
