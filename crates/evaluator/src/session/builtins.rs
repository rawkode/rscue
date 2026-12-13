//! Link CUE-defined standard library packages before compilation. The caller's
//! graph stays immutable. Rust-only imports never require a copy.
use std::borrow::Cow;

use rscue_core::{InMemorySourceMap, SourceMap};
use rscue_loader::{LoadResult, LoadedFile, LoadedPackage};

pub(super) fn link<'a>(
    loaded: &'a LoadResult,
    sources: &mut InMemorySourceMap,
) -> Cow<'a, LoadResult> {
    let mut graph = Cow::Borrowed(loaded);
    for name in loaded.packages.iter().flat_map(|p| &p.stdlib_imports) {
        let Some(source) = rscue_stdlib::pkg::tool::source(name) else {
            continue;
        };
        if graph.by_key.contains_key(name) {
            continue;
        }
        let graph = graph.to_mut();
        graph.by_key.insert(name.clone(), graph.packages.len());
        graph.packages.push(LoadedPackage {
            import_path: name.clone(),
            package_name: name.rsplit('/').next().map(str::to_owned),
            files: vec![LoadedFile {
                file_id: sources.add_file(name.as_str(), source.to_owned()),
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
