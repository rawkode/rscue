//! High-level evaluation session and public API for `rscue-cli`, `rscue-conformance`, and callers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rayon::prelude::*;
use rscue_core::{
    Diagnostic, DiagnosticSink, FileId, FileSystem, InMemorySourceMap, Interner, LabelId,
    LabelKind, MemoryFileSystem, OsFileSystem, PkgId, SourceFile, SourceMap, VecDiagnosticSink,
};
use rscue_hir::{Compiler, CueCompiler, HirArena, HirExpr, HirExprId, ParsedFile, ResolvedRef};
use rscue_loader::{
    CueModFileParser, CuePackageLoader, DefaultCueLoader, LoadOptions, LoadResult, ModFileParser,
    PackageLoader,
};
use rscue_parser::{ParserConfig, parse_file_with_config};
use rscue_stdlib::{DefaultStdlibRegistry, StdlibRegistry};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::engine::{CueEvalEngine, EngineSnapshot, TagBinding};
use crate::error::EvalError;
use crate::graph::{ResolvedImportEntry, VertexValue};
use crate::tags;
use crate::traits::Evaluator;
use crate::value_view::{EvalNode, EvaluatedValue, freeze_evaluated};

const EXPR_SYNTHETIC_FIELD: &str = "_rscue_eval_expr_";

/// Minimum number of root packages (e.g. from `./...`) before roots are evaluated on
/// parallel worker engines.
const PARALLEL_ROOTS_MIN: usize = 4;

/// Minimum number of unique loaded files before parsing runs in parallel on `rayon`.
const PARALLEL_PARSE_MIN_FILES: usize = 16;

/// Upper bound on worker engines cloned for parallel root evaluation.
const PARALLEL_EVAL_MAX_WORKERS: usize = 16;

/// A worker has its own engine, cloned interner and arena. For packages
/// containing only literal data the setup can cost more than the field
/// evaluation. Use a coarser grain there. A small computation (a comprehension,
/// a reference or a builtin) can expand arbitrarily, so keep full parallelism.
fn root_workers(hir: &HirArena, roots: usize) -> usize {
    const LITERALS_PER_WORKER: usize = 16 * 1024;
    if roots < PARALLEL_ROOTS_MIN {
        return 1;
    }
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(roots)
        .min(PARALLEL_EVAL_MAX_WORKERS);
    let count = hir.expr_count();
    let budget = (count / LITERALS_PER_WORKER).max(1);
    if budget < workers
        && (0..count).all(|i| {
            matches!(
                hir.expr(HirExprId::from_raw(i as u32)),
                HirExpr::Null(_)
                    | HirExpr::Bool { .. }
                    | HirExpr::Int { .. }
                    | HirExpr::Float { .. }
                    | HirExpr::String { .. }
                    | HirExpr::Bytes { .. }
                    | HirExpr::Struct { .. }
                    | HirExpr::List { .. }
            )
        })
    {
        budget
    } else {
        workers
    }
}

/// Stack size for evaluator threads so deep acyclic evaluation chains never overflow.
const EVAL_STACK_SIZE: usize = 32 * 1024 * 1024;

/// Compiled package tuple: `(loaded index, pkg id, hir package, allow embedding siblings)`.
type CompiledPkg = (usize, PkgId, rscue_hir::HirPackageId, bool);

/// Configuration controlling package loading, tags, `-e` expression selection, and semantics.
#[derive(Clone, Debug, Default)]
pub struct EvalOptions {
    /// Emulate Go CUE v0.18.0 dynamic key and JSON cycle behavior for export.
    pub go_cue_018_compat: bool,
    /// CLI `-t` tags (`key=val` or bare `key`).
    pub tags: Vec<TagBinding>,
    /// Enable `-T` system tag variable injection (`@tag(..., var=os|arch|cwd|...)`).
    pub inject_vars: bool,
    /// Include `*_test.cue` files in main module packages.
    pub include_tests: bool,
    /// Include `*_tool.cue` files in main module packages.
    pub include_tools: bool,
    /// Report unused imports, let bindings and field aliases as compile errors.
    pub check_unused: bool,
    /// Enforce concrete export semantics (`-c` / concrete export mode).
    pub concrete: bool,
    /// Include definitions and hidden fields when inspecting/exporting (`-a`).
    pub all_definitions: bool,
    /// Optional `-e` CUE expression evaluated inside the primary root package.
    pub expression: Option<String>,
    /// Optional `-p` package name filter/override.
    pub package_name: Option<String>,
    /// When `true`, float bounds (`>1.0`) promote `int` literals (`2 & >1.0 & <3.0 -> 2.0`).
    pub promote_float_bounds: bool,
    /// Optional explicit language version override (e.g. `"v0.14.1"`, `"v0.18.0"`).
    pub language_version_override: Option<String>,
    /// Dialect for standalone inputs. A dependency always retains its own
    /// module version. None keeps the embedding API's legacy defaults.
    pub fallback_language_version: Option<String>,
    /// Underlying loader options (`build`, `cache_roots`, `parallel`, etc.).
    pub load_options: LoadOptions,
    /// Per-file syntax restrictions keyed by loaded source path. The default
    /// is the full CUE language. These apply before HIR lowering.
    pub input_forms: std::collections::BTreeMap<PathBuf, rscue_parser::FileForm>,
    /// Skip freeing evaluator arenas after evaluation. Intended for short-lived processes
    /// (the CLI), where the OS reclaims memory at exit far faster than recursive drops.
    pub skip_teardown: bool,
    /// Freeze root values only as far as data exporters (JSON/YAML/text) need: optional
    /// field values and pattern constraints are omitted from the result.
    pub export_data_only: bool,
    /// Retain source comments for CUE exporters that request field documentation.
    pub retain_field_docs: bool,
}

impl EvalOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses and adds a `-t` tag (`"key=val"` or `"key"`).
    pub fn with_tag(mut self, raw: impl AsRef<str>) -> Self {
        self.tags.push(TagBinding::parse(raw.as_ref()));
        self
    }

    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for t in tags {
            self.tags.push(TagBinding::parse(t.as_ref()));
        }
        self
    }

    pub fn with_inject_vars(mut self, inject_vars: bool) -> Self {
        self.inject_vars = inject_vars;
        self
    }

    pub fn with_expr(mut self, expr: impl Into<String>) -> Self {
        self.expression = Some(expr.into());
        self
    }

    pub fn with_package(mut self, pkg: impl Into<String>) -> Self {
        self.package_name = Some(pkg.into());
        self
    }

    pub fn with_concrete(mut self, concrete: bool) -> Self {
        self.concrete = concrete;
        self
    }

    pub fn with_all_definitions(mut self, all: bool) -> Self {
        self.all_definitions = all;
        self
    }

    pub fn with_promote_float_bounds(mut self, promote: bool) -> Self {
        self.promote_float_bounds = promote;
        self
    }

    pub fn with_language_version(mut self, ver: impl Into<String>) -> Self {
        self.language_version_override = Some(ver.into());
        self
    }

    pub fn effective_load_options(&self) -> LoadOptions {
        let mut opts = self.load_options.clone();
        opts.build.include_tests |= self.include_tests;
        opts.build.include_tools |= self.include_tools;
        for t in &self.tags {
            match t {
                TagBinding::KeyValue { key, value } => {
                    opts.build.tags.push(format!("{key}={value}"));
                }
                TagBinding::Flag { key } => {
                    opts.build.tags.push(key.clone());
                }
            }
        }
        opts
    }
}

/// Result returned by [`CueEvaluator`] / [`EvalSession`].
#[derive(Clone, Debug)]
pub struct EvalOutput {
    /// Primary evaluated value (either primary root package or evaluated `-e` expression).
    pub value: EvaluatedValue,
    /// All evaluated root targets `(canonical_key, value)` when loading patterns such as `./...`.
    pub roots: Vec<(String, EvaluatedValue)>,
    /// Diagnostics collected during loading, parsing, lowering, and evaluation.
    pub diagnostics: Vec<Diagnostic>,
    /// Source map holding all loaded `.cue` files.
    pub source_map: InMemorySourceMap,
}

impl EvalOutput {
    #[inline]
    pub fn has_errors(&self) -> bool {
        self.roots.iter().any(|(_, root)| root.has_value_errors())
            || self
                .diagnostics
                .iter()
                .any(|d| d.severity == rscue_core::Severity::Error)
    }
}

/// Reusable CUE evaluator wrapping loader, stdlib registry, and evaluation session.
#[derive(Debug)]
pub struct CueEvaluator {
    stdlib: &'static DefaultStdlibRegistry,
}

impl Default for CueEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl CueEvaluator {
    pub fn new() -> Self {
        Self {
            stdlib: DefaultStdlibRegistry::shared(),
        }
    }

    /// Evaluates one or more target paths/packages under `work_dir` on the OS filesystem.
    pub fn eval_dir(
        &self,
        work_dir: &Path,
        targets: &[&str],
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        let mut loader = DefaultCueLoader::default();
        let mut source_map = InMemorySourceMap::new();
        let mut diags = VecDiagnosticSink::new();
        let load_opts = options.effective_load_options();
        let args = if targets.is_empty() { vec!["."] } else { targets.to_vec() };
        let loaded = loader.load_args(work_dir, &args, &load_opts, &mut source_map, &mut diags)?;
        self.eval_loaded_with_fs(&loaded, source_map, diags, &OsFileSystem, options)
    }

    /// Evaluates targets inside any [`FileSystem`] (ideal for [`MemoryFileSystem`] tests).
    pub fn eval_fs<F: FileSystem>(
        &self,
        fs: F,
        work_dir: &Path,
        targets: &[&str],
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        let mut loader = CuePackageLoader::with_offline_fs(fs);
        let mut source_map = InMemorySourceMap::new();
        let mut diags = VecDiagnosticSink::new();
        let load_opts = options.effective_load_options();
        let args = if targets.is_empty() { vec!["."] } else { targets.to_vec() };
        let loaded = loader.load_args(work_dir, &args, &load_opts, &mut source_map, &mut diags)?;
        let fs_ref = loader.fs();
        self.eval_loaded_with_fs(&loaded, source_map, diags, fs_ref, options)
    }

    /// Evaluates an explicit list of `.cue` files on the OS filesystem.
    pub fn eval_files(
        &self,
        work_dir: &Path,
        files: &[&Path],
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        let mut loader = DefaultCueLoader::default();
        let mut source_map = InMemorySourceMap::new();
        let mut diags = VecDiagnosticSink::new();
        let load_opts = options.effective_load_options();
        let loaded = loader.load_files(work_dir, files, &load_opts, &mut source_map, &mut diags)?;
        self.eval_loaded_with_fs(&loaded, source_map, diags, &OsFileSystem, options)
    }

    /// Evaluates an explicit list of `.cue` files inside any [`FileSystem`].
    pub fn eval_files_fs<F: FileSystem>(
        &self,
        fs: F,
        work_dir: &Path,
        files: &[&Path],
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        self.eval_files_in_map(fs, work_dir, files, options, InMemorySourceMap::new())
    }

    fn eval_files_in_map<F: FileSystem>(
        &self,
        fs: F,
        work_dir: &Path,
        files: &[&Path],
        options: &EvalOptions,
        mut source_map: InMemorySourceMap,
    ) -> Result<EvalOutput, EvalError> {
        let mut loader = CuePackageLoader::with_offline_fs(fs);
        let mut diags = VecDiagnosticSink::new();
        let load_opts = options.effective_load_options();
        let loaded = loader.load_files(work_dir, files, &load_opts, &mut source_map, &mut diags)?;
        let fs_ref = loader.fs();
        self.eval_loaded_with_fs(&loaded, source_map, diags, fs_ref, options)
    }

    /// Evaluates a standalone inline CUE source string in an isolated [`MemoryFileSystem`].
    pub fn eval_source(
        &self,
        source: &str,
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        self.eval_source_with_map(source, options, InMemorySourceMap::new())
    }

    /// Evaluate isolated inline source while preserving file IDs from previous batch items.
    pub fn eval_source_with_map(
        &self,
        source: &str,
        options: &EvalOptions,
        source_map: InMemorySourceMap,
    ) -> Result<EvalOutput, EvalError> {
        let fs = MemoryFileSystem::new();
        let root = Path::new("/inline");
        fs.add_dir(root);
        // The loader reuses existing IDs by path, even across isolated file systems.
        let mut path = root.join("input.cue");
        let mut index = source_map.files().len();
        while source_map.file_by_path(&path.to_string_lossy()).is_some() {
            path = root.join(format!("input-{index}.cue"));
            index += 1;
        }
        fs.add_file(&path, source.as_bytes());
        self.eval_files_in_map(fs, root, &[&path], options, source_map)
    }

    /// Evaluates an already-loaded [`LoadResult`] + [`InMemorySourceMap`].
    pub fn eval_loaded(
        &self,
        loaded: &LoadResult,
        source_map: InMemorySourceMap,
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        self.eval_loaded_with_fs(
            loaded,
            source_map,
            VecDiagnosticSink::new(),
            &OsFileSystem,
            options,
        )
    }

    pub fn eval_loaded_with_fs<F: FileSystem>(
        &self,
        loaded: &LoadResult,
        source_map: InMemorySourceMap,
        diags: VecDiagnosticSink,
        fs: &F,
        options: &EvalOptions,
    ) -> Result<EvalOutput, EvalError> {
        let roots = &loaded.roots[..loaded.roots.len().min(1)];
        let request = selection::Request::single(options, roots);
        self.evaluate(loaded, source_map, diags, fs, options, request)
    }

    /// Evaluate selectors for all roots in root-major, selector-minor order.
    pub fn eval_expressions(
        &self,
        loaded: &LoadResult,
        source_map: InMemorySourceMap,
        fs: &impl FileSystem,
        options: &EvalOptions,
        expressions: &[String],
    ) -> Result<EvalOutput, EvalError> {
        self.evaluate(
            loaded,
            source_map,
            VecDiagnosticSink::new(),
            fs,
            options,
            selection::Request::batch(expressions, &loaded.roots),
        )
    }

    /// Evaluate selectors and record the decoded value at each `@embed` span.
    /// This lets source-preserving tools inline exactly what was evaluated
    /// without reading files a second time. The supplied map is cleared first.
    pub fn eval_expressions_with_embeds(
        &self,
        loaded: &LoadResult,
        source_map: InMemorySourceMap,
        fs: &impl FileSystem,
        options: &EvalOptions,
        expressions: &[String],
        embeds: &mut crate::embed::EmbeddedValues,
    ) -> Result<EvalOutput, EvalError> {
        embeds.clear();
        let mut request = selection::Request::batch(expressions, &loaded.roots);
        request.embeds = Some(embeds);
        self.evaluate(
            loaded,
            source_map,
            VecDiagnosticSink::new(),
            fs,
            options,
            request,
        )
    }

    /// Parse and compile a loaded package graph without evaluating its values.
    /// Uses the same per-module dialect, tag bindings, embeds, built-ins and
    /// unused binding checks as evaluation, including for multiple roots.
    pub fn check_loaded(
        &self,
        loaded: &LoadResult,
        source_map: &mut InMemorySourceMap,
        diags: &mut VecDiagnosticSink,
        fs: &impl FileSystem,
        options: &EvalOptions,
    ) -> Result<(), EvalError> {
        self.prepare(
            loaded,
            source_map,
            diags,
            fs,
            options,
            selection::Request::single(options, &loaded.roots),
        )?;
        Ok(())
    }

    fn prepare<'a>(
        &self,
        loaded: &'a LoadResult,
        source_map: &mut InMemorySourceMap,
        diags: &mut VecDiagnosticSink,
        fs: &impl FileSystem,
        options: &EvalOptions,
        mut request: selection::Request<'_>,
    ) -> Result<(std::borrow::Cow<'a, LoadResult>, Program), EvalError> {
        if loaded.packages.is_empty() || loaded.roots.is_empty() {
            return Err(EvalError::MissingPackage(
                "no CUE packages loaded".to_string(),
            ));
        }

        let mut compiler = CueCompiler::new().with_unused_checks(options.check_unused);
        let mut parsed_files_by_id: FxHashMap<FileId, _> = FxHashMap::default();
        let mut schemas = Vec::new();

        // The v0.18 dialect stabilizes both aliasv2 and explicitopen. A
        // library caller with no version policy can use both generations.
        let mut version_cache = FxHashMap::default();
        let mut dialect = |root: Option<&Path>| {
            let version =
                language_version(root, options, fs, &CueModFileParser, &mut version_cache);
            let legacy = version < (0, 18);
            let unrestricted = root.is_none()
                && options.language_version_override.is_none()
                && options.fallback_language_version.is_none();
            ParserConfig {
                allow_list_newlines: version >= (0, 17),
                allow_prefix_alias: legacy,
                allow_postfix_alias: !legacy || unrestricted,
                allow_postfix_ellipsis: !legacy || unrestricted,
                ..ParserConfig::default()
            }
        };

        let expressions = request.expressions;
        // Keep synthetic bindings out of the user's namespace, even when a
        // selector references a name that is missing from the package.
        let mut prefix = EXPR_SYNTHETIC_FIELD.to_owned();
        if !expressions.is_empty() {
            while loaded
                .packages
                .iter()
                .flat_map(|pkg| &pkg.files)
                .filter_map(|file| source_map.get_file(file.file_id))
                .any(|file| file.source().contains(&prefix))
                || expressions.iter().any(|expr| expr.contains(&prefix))
            {
                prefix.push('_');
            }
        }
        let selectors: Vec<_> = (0..expressions.len())
            .map(|i| format!("{prefix}{i}"))
            .collect();

        // Parse each expression once per distinct dialect. Experiments in
        // ordinary source files never leak into the command-line expression.
        let mut groups: Vec<(ParserConfig, Vec<FileId>)> = Vec::new();
        let mut selector_groups = FxHashMap::default();
        if !selectors.is_empty() {
            for &idx in request.roots {
                let config = dialect(loaded.packages[idx].module_root.as_deref());
                let group = groups.iter().position(|(cfg, _)| *cfg == config);
                let group = if let Some(group) = group {
                    group
                } else {
                    let mut ids = Vec::with_capacity(expressions.len());
                    for (expression, label) in expressions.iter().zip(&selectors) {
                        let id = source_map.add_file(request.source_name, expression.clone());
                        let parsed = request.parse(id, expression, label, config, diags)?;
                        builtins::infer(&mut compiler, &parsed.1, &mut schemas);
                        parsed_files_by_id.insert(id, parsed);
                        ids.push(id);
                    }
                    groups.push((config, ids));
                    groups.len() - 1
                };
                selector_groups.insert(idx, group);
            }
        }
        let linked = builtins::link(loaded, source_map, &schemas, request.roots);
        let loaded = linked.as_ref();

        // Parse every unique FileId once (in parallel for large multi-package loads).
        let mut unique_file_ids = Vec::new();
        let mut seen_file_ids: FxHashSet<FileId> = FxHashSet::default();
        let mut legacy = Vec::with_capacity(loaded.packages.len());
        for pkg in &loaded.packages {
            let config = dialect(pkg.module_root.as_deref());
            legacy.push(config.allow_prefix_alias);
            for lf in &pkg.files {
                if seen_file_ids.insert(lf.file_id) {
                    unique_file_ids.push((lf.file_id, config));
                }
            }
        }
        parsed_files_by_id.reserve(unique_file_ids.len());
        if loaded.roots.len() >= PARALLEL_ROOTS_MIN
            && unique_file_ids.len() >= PARALLEL_PARSE_MIN_FILES
        {
            let parsed_batch: Vec<_> = unique_file_ids
                .par_iter()
                .map(|&(fid, config)| {
                    let src = source_map.get_file(fid).map(|sf| sf.source()).unwrap_or("");
                    let mut local_diags = VecDiagnosticSink::new();
                    let parsed = parse_file_with_config(fid, src, config, &mut local_diags);
                    (fid, parsed, local_diags.into_diagnostics())
                })
                .collect();
            for (fid, parsed, local_diags) in parsed_batch {
                parsed_files_by_id.insert(fid, parsed);
                for diag in local_diags {
                    diags.emit(diag);
                }
            }
        } else {
            for (fid, config) in unique_file_ids {
                let src = source_map.get_file(fid).map(|sf| sf.source()).unwrap_or("");
                parsed_files_by_id.insert(fid, parse_file_with_config(fid, src, config, diags));
            }
        }

        if !options.input_forms.is_empty() {
            let mut checked = FxHashSet::default();
            for file in loaded
                .roots
                .iter()
                .flat_map(|&idx| &loaded.packages[idx].files)
            {
                if let Some(&form) = options.input_forms.get(&file.path)
                    && checked.insert(file.file_id)
                    && let Some((ast, arena)) = parsed_files_by_id.get(&file.file_id)
                {
                    form.validate(ast, arena, diags);
                }
            }
        }

        let tags = tags::prepare(
            &options.tags,
            options.inject_vars,
            loaded,
            &parsed_files_by_id,
            diags,
        )?;

        let mut docs = docs::SourceDocs::default();
        if options.retain_field_docs {
            for (&id, (file, arena)) in &parsed_files_by_id {
                if let Some(src) = source_map.get_file(id) {
                    docs::collect(&mut docs, file, arena, src.source());
                }
            }
        }

        // Compile all loaded packages into one shared HirArena with distinct PkgIds
        let mut hir = HirArena::for_syntax(parsed_files_by_id.values().map(|(_, arena)| arena));
        let mut compiled_pkgs = Vec::with_capacity(loaded.packages.len());

        for (idx, (lpkg, allow_siblings)) in loaded.packages.iter().zip(legacy).enumerate() {
            let pkg_id = PkgId::new(idx as u32);
            let mut pfs: Vec<ParsedFile<'_>> = Vec::with_capacity(lpkg.files.len() + 1);
            for lf in &lpkg.files {
                if let Some((ast_file, ast_arena)) = parsed_files_by_id.get(&lf.file_id) {
                    pfs.push(ParsedFile::new(ast_file, ast_arena));
                }
            }
            if let Some(&group) = selector_groups.get(&idx) {
                for id in &groups[group].1 {
                    let (file, arena) = &parsed_files_by_id[id];
                    pfs.push(ParsedFile::new(file, arena));
                }
            }
            let first_attr = hir.attrs().len();
            let hir_pkg = compiler.compile_package(&pfs, pkg_id, &mut hir, diags);

            // Skip the HIR walk on packages with no embed attributes.
            // Use the parsed attributes rather than scanning the source again.
            if hir.attrs()[first_attr..]
                .iter()
                .any(|a| hir.str(a.name) == "embed")
            {
                // A standalone library session can embed relative to its
                // package. The CLI requires an enclosing working module.
                let root = if options.load_options.use_working_module {
                    // An empty cue.mod directory is a discovery boundary
                    // but does not declare a module.
                    lpkg.module_root
                        .as_deref()
                        .filter(|_| lpkg.module_path.is_some())
                } else {
                    Some(lpkg.module_root.as_deref().unwrap_or(&lpkg.dir))
                };
                for error in crate::embed::inject_embeds(
                    fs,
                    root,
                    crate::embed::Sources::Session(source_map),
                    &mut hir,
                    hir_pkg,
                    request.embeds.as_deref_mut(),
                ) {
                    diags.emit(error);
                }
            }

            compiled_pkgs.push((idx, pkg_id, hir_pkg, allow_siblings));
        }
        if options.skip_teardown {
            std::mem::forget(parsed_files_by_id);
        }

        let docs = docs::bind(&hir, docs);
        Ok((
            linked,
            Program {
                hir,
                packages: compiled_pkgs,
                docs,
                tags,
                selectors,
            },
        ))
    }

    fn evaluate(
        &self,
        loaded: &LoadResult,
        mut source_map: InMemorySourceMap,
        mut diags: VecDiagnosticSink,
        fs: &impl FileSystem,
        options: &EvalOptions,
        request: selection::Request<'_>,
    ) -> Result<EvalOutput, EvalError> {
        let expressions = request.expressions;
        let root_indices = request.roots;
        let (linked, program) =
            self.prepare(loaded, &mut source_map, &mut diags, fs, options, request)?;
        let loaded = linked.as_ref();
        let Program {
            mut hir,
            packages: compiled_pkgs,
            docs,
            tags,
            selectors,
        } = program;
        let total_source_bytes: usize = loaded
            .packages
            .iter()
            .flat_map(|p| &p.files)
            .filter_map(|lf| source_map.get_file(lf.file_id))
            .map(|sf| sf.source().len())
            .sum();

        let workers = if expressions.is_empty() {
            root_workers(&hir, loaded.roots.len())
        } else {
            1
        };
        if workers > 1 {
            let all_diags = diags.into_diagnostics();
            let roots = self.eval_roots_parallel(
                loaded,
                &mut hir,
                &compiled_pkgs,
                options,
                &all_diags,
                EvalInputs {
                    sources: &source_map,
                    docs: &docs,
                    tags: &tags,
                },
                workers,
            )?;
            if options.skip_teardown {
                std::mem::forget(hir);
            }
            let primary_val = roots[0].1.clone();
            return Ok(EvalOutput {
                value: primary_val,
                roots,
                diagnostics: all_diags,
                source_map,
            });
        }

        let run_eval = || -> Result<EvalOutput, EvalError> {
            let mut engine = CueEvalEngine::new(
                &mut hir,
                self.stdlib,
                Vec::new(),
                false,
                options.promote_float_bounds,
            );

            engine.state.sources = Some(&source_map);
            engine.state.prepared_tags = Some(&tags);
            engine.state.go_cue_018_compat = options.go_cue_018_compat;
            register_packages(&mut engine, self.stdlib, loaded, &compiled_pkgs);

            let all_diags = diags.into_diagnostics();
            let shared: Arc<[Diagnostic]> = all_diags.clone().into();

            if !selectors.is_empty() {
                let mut roots = Vec::with_capacity(root_indices.len() * selectors.len());
                let mut memo = FxHashMap::default();
                for &idx in root_indices {
                    // Detach all selectors before evaluating any of them. A
                    // reference to self must see only the user's fields.
                    let vertices: smallvec::SmallVec<[_; 2]> = selectors
                        .iter()
                        .rev()
                        .map(|label| selector_vertex(&mut engine, idx, label))
                        .collect();
                    for (vertex, found) in vertices.into_iter().rev() {
                        if found {
                            engine.eval_vertex(vertex);
                            engine.materialize_recursive(vertex);
                        }
                        let selection = if found {
                            selection::origin(
                                &engine.state.arena,
                                engine.state.hir,
                                engine.state.packages[idx].root_vertex,
                                vertex,
                            )
                        } else {
                            None
                        };
                        let selected = selection.as_ref().map_or(vertex, |origin| origin.target);
                        let node = crate::value_view::partial::freeze_selection(
                            vertex,
                            selected,
                            &engine.state,
                        )
                        .unwrap_or_else(|| {
                            freeze_evaluated(vertex, &engine.state, &mut memo, false, &docs)
                        });
                        let selection = selection.map(|origin| origin.location);
                        roots.push((
                            loaded.packages[idx].import_path.clone(),
                            EvaluatedValue::with_diagnostics(node, Arc::clone(&shared))
                                .with_selection(selection),
                        ));
                    }
                }
                return Ok(EvalOutput {
                    value: roots[0].1.clone(),
                    roots,
                    diagnostics: all_diags,
                    source_map,
                });
            }

            let mut roots_out = Vec::with_capacity(loaded.roots.len());
            let mut memo: FxHashMap<_, Arc<EvalNode>> = FxHashMap::default();
            for &ridx in &loaded.roots {
                let root_vid = engine.eval_package(ridx);
                let node = freeze_evaluated(
                    root_vid,
                    &engine.state,
                    &mut memo,
                    options.export_data_only,
                    &docs,
                );
                let eval_val = EvaluatedValue::with_diagnostics(node, Arc::clone(&shared));
                let key = loaded.packages[ridx].import_path.clone();
                roots_out.push((key, eval_val));
            }

            if options.skip_teardown {
                std::mem::forget(memo);
                std::mem::forget(engine);
            } else {
                drop(engine);
            }
            let primary_val = roots_out[0].1.clone();
            Ok(EvalOutput {
                value: primary_val,
                roots: roots_out,
                diagnostics: all_diags,
                source_map,
            })
        };

        let out = if loaded.packages.len() > 2 || total_source_bytes > 1024 {
            std::thread::scope(|s| {
                std::thread::Builder::new()
                    .name("rscue-evaluator".to_string())
                    .stack_size(EVAL_STACK_SIZE)
                    .spawn_scoped(s, run_eval)
                    .map_err(|e| EvalError::Eval(format!("failed to spawn eval thread: {e}")))?
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
        } else {
            run_eval()
        }?;
        if options.skip_teardown {
            std::mem::forget(hir);
        }
        Ok(out)
    }
}

impl CueEvaluator {
    /// Evaluates every root package on `workers` threads. Each worker owns a clone of the
    /// compiled HIR and an independent engine (optionally seeded with pre-evaluated shared
    /// non-root dependencies), pulling roots from a shared queue; results are returned in root order.
    #[allow(clippy::too_many_arguments)]
    fn eval_roots_parallel(
        &self,
        loaded: &LoadResult,
        hir: &mut HirArena,
        compiled_pkgs: &[CompiledPkg],
        options: &EvalOptions,
        all_diags: &[Diagnostic],
        inputs: EvalInputs<'_>,
        workers: usize,
    ) -> Result<Vec<(String, EvaluatedValue)>, EvalError> {
        let n = loaded.roots.len();
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<(String, EvaluatedValue)>>> = Mutex::new(vec![None; n]);

        let import_targets_by_pkg = build_import_targets(self.stdlib, loaded, compiled_pkgs);
        let base_snapshot = preevaluate_shared_deps(
            self.stdlib,
            loaded,
            hir,
            compiled_pkgs,
            &import_targets_by_pkg,
            inputs,
            options,
        )?;
        let shared_hir: &HirArena = &*hir;
        let shared: Arc<[Diagnostic]> = all_diags.into();
        let worker = || {
            let mut local_hir = shared_hir.clone();
            let mut engine = match base_snapshot {
                Some(ref snap) => CueEvalEngine::from_snapshot(
                    &mut local_hir,
                    self.stdlib,
                    snap,
                    Vec::new(),
                    false,
                    options.promote_float_bounds,
                ),
                None => {
                    let mut e = CueEvalEngine::new(
                        &mut local_hir,
                        self.stdlib,
                        Vec::new(),
                        false,
                        options.promote_float_bounds,
                    );
                    register_packages_with_targets(
                        &mut e,
                        loaded,
                        compiled_pkgs,
                        &import_targets_by_pkg,
                    );
                    e
                }
            };
            engine.state.sources = Some(inputs.sources);
            engine.state.prepared_tags = Some(inputs.tags);
            engine.state.go_cue_018_compat = options.go_cue_018_compat;
            let mut memo: FxHashMap<_, Arc<EvalNode>> = FxHashMap::default();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let ridx = loaded.roots[i];
                let root_vid = engine.eval_package(ridx);
                let node = freeze_evaluated(
                    root_vid,
                    &engine.state,
                    &mut memo,
                    options.export_data_only,
                    inputs.docs,
                );
                let item = (
                    loaded.packages[ridx].import_path.clone(),
                    EvaluatedValue::with_diagnostics(node, Arc::clone(&shared)),
                );
                results.lock().unwrap_or_else(PoisonError::into_inner)[i] = Some(item);
            }
            if options.skip_teardown {
                std::mem::forget(memo);
                std::mem::forget(engine);
                std::mem::forget(local_hir);
            }
        };

        std::thread::scope(|s| -> Result<(), EvalError> {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let handle = std::thread::Builder::new()
                    .name("rscue-evaluator".to_string())
                    .stack_size(EVAL_STACK_SIZE)
                    .spawn_scoped(s, worker)
                    .map_err(|e| EvalError::Eval(format!("failed to spawn eval thread: {e}")))?;
                handles.push(handle);
            }
            for handle in handles {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
            }
            Ok(())
        })?;

        Ok(results
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_iter()
            .map(|item| item.expect("every root evaluated by a worker"))
            .collect())
    }
}

mod docs;
pub(crate) use docs::FieldDocs;
mod builtins;
mod schema;
mod selection;
pub use schema::{CompiledSchema, SchemaInspection, SchemaSession};

#[derive(Clone, Copy)]
struct EvalInputs<'a> {
    sources: &'a InMemorySourceMap,
    docs: &'a FieldDocs,
    tags: &'a tags::Bindings,
}

struct Program {
    hir: HirArena,
    docs: FieldDocs,
    tags: tags::Bindings,
    packages: Vec<CompiledPkg>,
    selectors: Vec<String>,
}

fn selector_vertex(
    engine: &mut CueEvalEngine<'_, DefaultStdlibRegistry>,
    idx: usize,
    label: &str,
) -> (crate::VertexId, bool) {
    let root = engine.state.packages[idx].root_vertex;
    engine.eval_vertex_inner(root);
    let pkg_id = engine.state.packages[idx].pkg_id;
    let label =
        engine
            .state
            .hir
            .interner_mut()
            .intern_label(label, LabelKind::Hidden, Some(pkg_id));
    if let VertexValue::Struct(st) = &mut engine.state.arena.vertex_mut(root).value {
        let fields = Arc::make_mut(st);
        // The synthetic declarations follow the package files, so normal
        // selections come off the end without rebuilding the field index.
        if let Some(slot) = fields.fields.pop_if(|slot| slot.label == label) {
            if let Some(index) = &mut fields.field_index {
                index.remove(&label);
            }
            return (slot.value, true);
        }
        if let Some(at) = fields.fields.iter().position(|slot| slot.label == label) {
            let slot = fields.fields.remove(at);
            fields.rebuild_field_index();
            return (slot.value, true);
        }
    }
    (root, false)
}

/// Pre-computes resolved package/stdlib import targets once per compiled package.
fn build_import_targets(
    stdlib: &DefaultStdlibRegistry,
    loaded: &LoadResult,
    compiled_pkgs: &[CompiledPkg],
) -> Vec<FxHashMap<String, ResolvedImportEntry>> {
    compiled_pkgs
        .iter()
        .map(|&(idx, _, _, _)| {
            let lpkg = &loaded.packages[idx];
            let mut import_targets = FxHashMap::default();
            for (raw, canonical) in &lpkg.resolved_import_map {
                if let Some(&target_idx) = loaded.by_key.get(canonical) {
                    import_targets.insert(raw.clone(), ResolvedImportEntry::Package(target_idx));
                } else if stdlib.has_package(canonical) {
                    import_targets
                        .insert(raw.clone(), ResolvedImportEntry::Stdlib(canonical.clone()));
                }
            }
            for stdlib_path in &lpkg.stdlib_imports {
                import_targets
                    .entry(stdlib_path.clone())
                    .or_insert_with(|| ResolvedImportEntry::Stdlib(stdlib_path.clone()));
            }
            import_targets
        })
        .collect()
}

/// Evaluates non-root dependency packages referenced by 2+ roots once on a base engine and
/// captures a quiescent snapshot for parallel worker engines.
fn preevaluate_shared_deps(
    stdlib: &DefaultStdlibRegistry,
    loaded: &LoadResult,
    hir: &mut HirArena,
    compiled_pkgs: &[CompiledPkg],
    import_targets_by_pkg: &[FxHashMap<String, ResolvedImportEntry>],
    inputs: EvalInputs<'_>,
    options: &EvalOptions,
) -> Result<Option<EngineSnapshot>, EvalError> {
    let root_set: FxHashSet<usize> = loaded.roots.iter().copied().collect();
    let mut dep_ref_counts = vec![0usize; loaded.packages.len()];
    for &ridx in &loaded.roots {
        let mut seen: FxHashSet<usize> = FxHashSet::default();
        let mut stack = vec![ridx];
        seen.insert(ridx);
        while let Some(cur) = stack.pop() {
            for entry in import_targets_by_pkg[cur].values() {
                if let ResolvedImportEntry::Package(target_idx) = *entry
                    && seen.insert(target_idx)
                {
                    if !root_set.contains(&target_idx) {
                        dep_ref_counts[target_idx] += 1;
                    }
                    stack.push(target_idx);
                }
            }
        }
    }
    let shared_deps: Vec<usize> = (0..loaded.packages.len())
        .filter(|&i| dep_ref_counts[i] >= 2)
        .collect();
    if shared_deps.is_empty() {
        return Ok(None);
    }

    let mut imported_def_labels: FxHashSet<LabelId> = FxHashSet::default();
    for raw_idx in 0..hir.expr_count() {
        if let HirExpr::Selector { base, label, .. } =
            *hir.expr(HirExprId::from_raw(raw_idx as u32))
            && label.is_definition()
            && matches!(
                hir.expr(base),
                HirExpr::Ref {
                    reference: ResolvedRef::Import { .. },
                    ..
                }
            )
        {
            imported_def_labels.insert(label);
        }
    }

    let snapshot = std::thread::scope(|s| -> Result<EngineSnapshot, EvalError> {
        let handle = std::thread::Builder::new()
            .name("rscue-pre-eval".to_string())
            .stack_size(EVAL_STACK_SIZE)
            .spawn_scoped(s, || {
                let mut base_engine = CueEvalEngine::new(
                    hir,
                    stdlib,
                    Vec::new(),
                    false,
                    options.promote_float_bounds,
                );
                base_engine.state.sources = Some(inputs.sources);
                base_engine.state.prepared_tags = Some(inputs.tags);
                base_engine.state.go_cue_018_compat = options.go_cue_018_compat;
                register_packages_with_targets(
                    &mut base_engine,
                    loaded,
                    compiled_pkgs,
                    import_targets_by_pkg,
                );
                for &dep_idx in &shared_deps {
                    let dep_root_vid = base_engine.state.packages[dep_idx].root_vertex;
                    base_engine.eval_vertex_inner(dep_root_vid);
                    if !imported_def_labels.is_empty()
                        && let VertexValue::Struct(ref st) =
                            base_engine.state.arena.vertex(dep_root_vid).value
                    {
                        let def_vids: Vec<_> = st
                            .fields
                            .iter()
                            .filter(|slot| {
                                slot.label.is_definition()
                                    && imported_def_labels.contains(&slot.label)
                            })
                            .map(|slot| slot.value)
                            .collect();
                        for val_vid in def_vids {
                            base_engine.eval_vertex_inner(val_vid);
                        }
                    }
                }
                base_engine.snapshot()
            })
            .map_err(|e| EvalError::Eval(format!("failed to spawn pre-eval thread: {e}")))?;
        Ok(handle
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload)))
    })?;
    Ok(Some(snapshot))
}

/// Registers every compiled package (with pre-computed import targets) in `engine`.
fn register_packages_with_targets(
    engine: &mut CueEvalEngine<'_, DefaultStdlibRegistry>,
    loaded: &LoadResult,
    compiled_pkgs: &[CompiledPkg],
    import_targets_by_pkg: &[FxHashMap<String, ResolvedImportEntry>],
) {
    for (&(idx, pkg_id, hir_pkg, allow_siblings), targets) in
        compiled_pkgs.iter().zip(import_targets_by_pkg)
    {
        engine.register_package(
            loaded.packages[idx].import_path.clone(),
            pkg_id,
            hir_pkg,
            allow_siblings,
            targets.clone(),
        );
    }
}

/// Registers every compiled package (with resolved package/stdlib imports) in `engine`.
fn register_packages(
    engine: &mut CueEvalEngine<'_, DefaultStdlibRegistry>,
    stdlib: &DefaultStdlibRegistry,
    loaded: &LoadResult,
    compiled_pkgs: &[CompiledPkg],
) {
    let targets = build_import_targets(stdlib, loaded, compiled_pkgs);
    register_packages_with_targets(engine, loaded, compiled_pkgs, &targets);
}

/// Session-oriented alias for [`CueEvaluator`] with bound default [`EvalOptions`].
#[derive(Debug, Default)]
pub struct EvalSession {
    evaluator: CueEvaluator,
    options: EvalOptions,
}

impl EvalSession {
    pub fn new(options: EvalOptions) -> Self {
        Self {
            evaluator: CueEvaluator::new(),
            options,
        }
    }

    pub fn eval_dir(&self, work_dir: &Path, targets: &[&str]) -> Result<EvalOutput, EvalError> {
        self.evaluator.eval_dir(work_dir, targets, &self.options)
    }

    pub fn eval_fs<F: FileSystem>(
        &self,
        fs: F,
        work_dir: &Path,
        targets: &[&str],
    ) -> Result<EvalOutput, EvalError> {
        self.evaluator.eval_fs(fs, work_dir, targets, &self.options)
    }

    pub fn eval_source(&self, source: &str) -> Result<EvalOutput, EvalError> {
        self.evaluator.eval_source(source, &self.options)
    }

    pub fn eval_files(&self, work_dir: &Path, files: &[&Path]) -> Result<EvalOutput, EvalError> {
        self.evaluator.eval_files(work_dir, files, &self.options)
    }
}

fn language_version<F: FileSystem>(
    module_root: Option<&Path>,
    options: &EvalOptions,
    fs: &F,
    parser: &CueModFileParser,
    cache: &mut FxHashMap<PathBuf, (u32, u32)>,
) -> (u32, u32) {
    if let Some(v) = &options.language_version_override {
        return language_series(v);
    }
    // With no version policy retain the library's legacy embedding and
    // alias support while allowing implicit list commas.
    let fallback = || {
        options
            .fallback_language_version
            .as_deref()
            .map_or((0, 17), language_series)
    };
    let Some(root) = module_root else {
        return fallback();
    };
    if let Some(&cached) = cache.get(root) {
        return cached;
    }
    let mod_cue_path = root.join("cue.mod").join("module.cue");
    let version = fs
        .read_source(&mod_cue_path)
        .ok()
        .and_then(|text| parser.parse_mod_file(&mod_cue_path, &text).ok())
        .and_then(|file| file.language)
        .map_or_else(fallback, |lang| language_series(&lang.version));
    cache.insert(root.to_path_buf(), version);
    version
}

fn language_series(ver: &str) -> (u32, u32) {
    let trimmed = ver.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor)
}
