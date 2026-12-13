//! Link CUE-defined standard library packages before compilation. The caller's
//! graph stays immutable. Rust-only imports never require a copy.
use std::borrow::Cow;

use rscue_core::{InMemorySourceMap, SourceMap};
use rscue_hir::CueCompiler;
use rscue_loader::{LoadResult, LoadedFile, LoadedPackage};
use rscue_parser::{AstArena, Expr, ExprId};
use rscue_stdlib::pkg::{package_by_name, tool};

pub(super) fn infer(compiler: &mut CueCompiler, arena: &AstArena, schemas: &mut Vec<&'static str>) {
    for index in 0..arena.expr_count() {
        let Expr::Ident(ident) = arena.expr(ExprId::from_raw(index as u32)) else {
            continue;
        };
        let name = arena.str(ident.name);
        if let Some(path) = package_by_name(name) {
            compiler.infer_import(name, path, ident.span);
            if tool::source(path).is_some() && !schemas.contains(&path) {
                schemas.push(path);
            }
        }
    }
}

pub(super) fn link<'a>(
    loaded: &'a LoadResult,
    sources: &mut InMemorySourceMap,
    schemas: &[&str],
    roots: &[usize],
) -> Cow<'a, LoadResult> {
    let mut graph = Cow::Borrowed(loaded);
    for &name in schemas {
        for &root in roots {
            graph.to_mut().packages[root]
                .resolved_import_map
                .entry(name.to_owned())
                .or_insert_with(|| name.to_owned());
        }
    }
    for name in loaded
        .packages
        .iter()
        .flat_map(|p| &p.stdlib_imports)
        .map(String::as_str)
        .chain(schemas.iter().copied())
    {
        let Some(source) = tool::source(name) else {
            continue;
        };
        if graph.by_key.contains_key(name) {
            continue;
        }
        let graph = graph.to_mut();
        graph.by_key.insert(name.to_owned(), graph.packages.len());
        graph.packages.push(LoadedPackage {
            import_path: name.to_owned(),
            package_name: name.rsplit('/').next().map(str::to_owned),
            files: vec![LoadedFile {
                file_id: sources.add_file(name, source.to_owned()),
                path: name.into(),
                header: Default::default(),
            }],
            dir: Default::default(),
            module_root: None,
            module_path: None,
            module_version: None,
            ignored_files: Vec::new(),
            orphaned_files: Vec::new(),
            stdlib_imports: Vec::new(),
            package_imports: Vec::new(),
            resolved_import_map: Default::default(),
        });
    }
    graph
}
