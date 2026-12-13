//! `@extern(embed)` and `@embed(...)` attribute parsing, file loading, and HIR injection.

use std::path::{Component, Path, PathBuf};

use rscue_core::{
    Diagnostic, FileSystem, IdxRange, InMemorySourceMap, Interner, LabelKind, MaterializedStruct,
    MaterializedValue, SourceFile, SourceMap, Span, VfsError, VfsErrorKind, decode_source,
};
use rscue_hir::{
    HirArena, HirAttrId, HirAttrItemId, HirBinaryOp, HirDecl, HirDeclId, HirExpr, HirExprId,
    HirField, HirFieldConjunct, HirPackageId, HirStruct, HirStructId, HirVisitor,
};
use rscue_parser::FieldConstraint;
use rscue_parser::ast::{AstArena, AttrId, File};
use rscue_parser::visit::{AstVisitor, walk_file};
use rscue_stdlib::{
    json_fmt,
    pkg::path::{clean_unix, match_unix},
    yaml,
};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::error::EvalError;

/// Decoded attributes keyed by location, for source-preserving tools.
pub type EmbeddedValues = std::collections::HashMap<Span, MaterializedValue>;

/// Parsed `@embed(...)` directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedSpec {
    /// Whether this embed loads a single file or a glob pattern.
    pub target: EmbedTarget,
    /// Optional explicit `type=...` override.
    pub kind: Option<String>,
    /// Whether `allowEmptyGlob` was passed.
    pub allow_empty_glob: bool,
}

/// Target of an `@embed(...)` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedTarget {
    /// `file=<path>`
    File(String),
    /// `glob=<pattern>`
    Glob(String),
}

/// Extracts all `file=` and `glob=` patterns from `@embed(...)` attributes in a parsed file.
#[must_use]
pub fn embed_patterns_in_ast(file: &File, arena: &AstArena) -> Vec<String> {
    let mut visitor = EmbedPatternCollector {
        patterns: Vec::new(),
    };
    walk_file(&mut visitor, arena, file);
    visitor.patterns
}

struct EmbedPatternCollector {
    patterns: Vec<String>,
}

impl AstVisitor for EmbedPatternCollector {
    fn visit_attr(&mut self, arena: &AstArena, id: AttrId) {
        let attr = arena.attr(id);
        let name = arena.interner().resolve_str(attr.name);
        if name != "embed" {
            return;
        }
        let body = arena.interner().resolve_str(attr.body);
        if let Some(spec) = parse_embed_body(body) {
            match spec.target {
                EmbedTarget::File(path) | EmbedTarget::Glob(path) => {
                    if !path.is_empty() {
                        self.patterns.push(path);
                    }
                }
            }
        }
    }
}

/// Parses the body of an `@embed(...)` attribute.
#[must_use]
pub fn parse_embed_body(body: &str) -> Option<EmbedSpec> {
    parse_spec(body).ok()
}

fn parse_spec(body: &str) -> Result<EmbedSpec, &'static str> {
    let mut file_val: Option<String> = None;
    let mut glob_val: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut allow_empty_glob = false;

    for raw_arg in split_attribute_arguments(body) {
        let arg = raw_arg.trim();
        if arg.is_empty() {
            continue;
        }
        if let Some((key, value)) = arg.split_once('=') {
            let key = key.trim();
            let value = unquote_attribute_value(value.trim());
            match key {
                "file" if !value.is_empty() => file_val = Some(value),
                "glob" if !value.is_empty() => glob_val = Some(value),
                "type" if !value.is_empty() => kind = Some(value),
                _ => {}
            }
        } else if arg == "allowEmptyGlob" {
            allow_empty_glob = true;
        }
    }

    let target = match (file_val, glob_val) {
        (Some(_), Some(_)) => return Err("attribute cannot have both file and glob field"),
        (None, None) => return Err("attribute must have file or glob field"),
        (Some(_), None) if allow_empty_glob => {
            return Err("allowEmptyGlob must be specified with a glob field");
        }
        (Some(file), None) => EmbedTarget::File(file),
        (None, Some(glob)) => EmbedTarget::Glob(glob),
    };

    Ok(EmbedSpec {
        target,
        kind,
        allow_empty_glob,
    })
}

/// Resolve and inject the embedded values of a package. When an attribute is
/// invalid, return the first error and leave the original declarations intact.
pub fn inject_embeds_in_package<F: FileSystem>(
    fs: &F,
    module_root: &Path,
    source_map: &InMemorySourceMap,
    hir: &mut HirArena,
    hir_pkg: HirPackageId,
) -> Result<(), EvalError> {
    match inject_embeds(fs, module_root, source_map, hir, hir_pkg, None)
        .into_iter()
        .next()
    {
        Some(error) => Err(EvalError::Embed(error.message)),
        None => Ok(()),
    }
}

#[derive(Default)]
struct EmbedSites {
    visited: FxHashSet<HirStructId>,
    attrs: Vec<(HirStructId, HirDeclId, HirAttrId)>,
}

impl HirVisitor for EmbedSites {
    fn visit_struct(&mut self, hir: &HirArena, id: HirStructId) {
        if !self.visited.insert(id) {
            return;
        }
        // Walk individual declarations. A merged field's attributes can
        // have identical text but refer to different files.
        for &decl in hir.decl_list(hir.hir_struct(id).decls) {
            let attrs = match hir.decl(decl) {
                HirDecl::Attr(a) => std::slice::from_ref(a),
                HirDecl::Field { conjunct, .. } => {
                    hir.attr_list(hir.field_conjunct(*conjunct).attrs)
                }
                HirDecl::DynamicField(d) => hir.attr_list(hir.dynamic_field(*d).attrs),
                HirDecl::Pattern(p) => hir.attr_list(hir.pattern(*p).attrs),
                _ => &[],
            };
            for &attr in attrs {
                if hir.str(hir.attr(attr).name) == "embed" {
                    self.attrs.push((id, decl, attr));
                }
            }
            self.visit_decl(hir, decl);
        }
    }
}

/// The evaluator reports all failed attributes with their own source spans.
pub(crate) fn inject_embeds<F: FileSystem>(
    fs: &F,
    module_root: &Path,
    source_map: &InMemorySourceMap,
    hir: &mut HirArena,
    hir_pkg: HirPackageId,
    mut captured: Option<&mut EmbeddedValues>,
) -> Vec<Diagnostic> {
    let pkg = hir.package(hir_pkg);
    let mut sites = EmbedSites::default();
    sites.visit_struct(hir, pkg.root_struct);
    if sites.attrs.is_empty() {
        return Vec::new();
    }
    let enabled = hir
        .module_list(pkg.modules)
        .iter()
        .filter_map(|&id| {
            let module = hir.module(id);
            hir.attr_list(module.attrs)
                .iter()
                .any(|&id| {
                    let attr = hir.attr(id);
                    hir.str(attr.name) == "extern" && hir.str(attr.body).trim() == "embed"
                })
                .then_some(module.file_id)
        })
        .collect::<FxHashSet<_>>();
    let injector = PackageEmbedLoader {
        fs,
        module_root,
        source_map,
    };
    let mut values = Vec::with_capacity(sites.attrs.len());
    let mut errors = Vec::new();
    for (owner, decl, id) in sites.attrs {
        let attr = hir.attr(id);
        let span = attr.span;
        if !enabled.contains(&span.file) {
            errors.push(Diagnostic::error(
                span,
                "@embed attribute requires a file-level @extern(embed) declaration",
            ));
            continue;
        }
        match injector.resolve_embed(hir.str(attr.body), span) {
            Ok(value) => {
                let expr = materialized_to_hir_expr(&value, span, hir);
                values.push((owner, decl, expr, span));
                if let Some(captured) = captured.as_deref_mut() {
                    captured.insert(span, value);
                }
            }
            Err(error) => {
                let message = match error {
                    EvalError::Embed(msg) => msg,
                    err => err.to_string(),
                };
                errors.push(Diagnostic::error(span, format!("@embed: {message}")));
            }
        }
    }
    if !errors.is_empty() {
        errors.sort_by_key(|d| d.primary_span().map(|s| (s.file, s.start)));
        return errors;
    }
    let mut changed = FxHashSet::default();
    for (owner, decl, expr, span) in values {
        let merge = |lhs, hir: &mut HirArena| {
            hir.alloc_expr(HirExpr::Binary {
                op: HirBinaryOp::And,
                lhs,
                rhs: expr,
                span,
            })
        };
        match *hir.decl(decl) {
            HirDecl::Attr(_) => {
                hir[decl] = HirDecl::Embedding(expr);
                changed.insert(owner);
            }
            HirDecl::Field { field, conjunct } => {
                hir[conjunct].value = merge(hir[conjunct].value, hir);
                hir[conjunct].attrs = without_embeds(hir[conjunct].attrs, hir);
                hir[field].attrs = without_embeds(hir[field].attrs, hir);
            }
            HirDecl::DynamicField(id) => {
                hir[id].value = merge(hir[id].value, hir);
                hir[id].attrs = without_embeds(hir[id].attrs, hir);
            }
            HirDecl::Pattern(id) => {
                hir[id].value = merge(hir[id].value, hir);
                hir[id].attrs = without_embeds(hir[id].attrs, hir);
            }
            _ => unreachable!("only declarations with @embed attributes are collected"),
        }
    }
    for id in changed {
        let embeddings = hir
            .decl_list(hir.hir_struct(id).decls)
            .iter()
            .filter_map(|&decl| match hir.decl(decl) {
                HirDecl::Embedding(expr) => Some(*expr),
                _ => None,
            })
            .collect::<Vec<_>>();
        hir[id].embeddings = hir.alloc_expr_list(embeddings);
        hir[id].attrs = without_embeds(hir[id].attrs, hir);
    }
    Vec::new()
}

// Once consumed, the directive must not survive as an ordinary attribute
// in a self-contained CUE value. Preserve the order of all other attributes.
fn without_embeds(attrs: IdxRange<HirAttrItemId>, hir: &mut HirArena) -> IdxRange<HirAttrItemId> {
    let keep: SmallVec<[_; 2]> = hir
        .attr_list(attrs)
        .iter()
        .copied()
        .filter(|&id| hir.str(hir.attr(id).name) != "embed")
        .collect();
    if keep.len() == hir.attr_list(attrs).len() {
        return attrs;
    }
    hir.alloc_attr_list(keep)
}

struct PackageEmbedLoader<'ctx, F: FileSystem> {
    fs: &'ctx F,
    module_root: &'ctx Path,
    source_map: &'ctx InMemorySourceMap,
}

impl<F: FileSystem> PackageEmbedLoader<'_, F> {
    fn resolve_embed(&self, body: &str, span: Span) -> Result<MaterializedValue, EvalError> {
        let spec = parse_spec(body).map_err(|message| EvalError::Embed(message.to_owned()))?;
        let Some(source_file) = self.source_map.get_file(span.file) else {
            return Err(EvalError::Embed(
                "cannot resolve @embed source file path".to_owned(),
            ));
        };
        let cue_file_path = rscue_core::rawarg::path(source_file.path());
        let base_dir = cue_file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(self.module_root);

        if module_relative(self.module_root, &cue_file_path).is_none() {
            return Err(EvalError::Embed(
                "cannot embed files from a file outside of the current module".to_owned(),
            ));
        }
        match &spec.target {
            EmbedTarget::File(rel_path) => {
                let target_path =
                    resolve_embed_path(self.fs, base_dir, rel_path, self.module_root)?;
                if self.fs.is_dir(&target_path) {
                    return Err(EvalError::Embed("cannot embed directories".to_owned()));
                }
                let data = self
                    .fs
                    .read_bytes(&target_path)
                    .map_err(|error| embed_io(rel_path, error))?;
                let effective_kind = infer_embed_kind(&target_path, spec.kind.as_deref())?;
                decode_embed_bytes(data, effective_kind)
            }
            EmbedTarget::Glob(pattern) => self.resolve_embed_glob(base_dir, pattern, &spec),
        }
    }

    fn resolve_embed_glob(
        &self,
        base_dir: &Path,
        pattern: &str,
        spec: &EmbedSpec,
    ) -> Result<MaterializedValue, EvalError> {
        validate_relative_embed_spec(pattern)?;
        let segments: Vec<_> = pattern.split('/').collect();
        for &segment in &segments {
            if segment != "**" {
                match_unix(segment, "").map_err(|e| {
                    EvalError::Embed(format!("invalid glob pattern {pattern:?}: {}", e.message))
                })?;
            }
        }
        if spec.kind.is_none()
            && !segments
                .last()
                .and_then(|name| name.rsplit_once('.'))
                .is_some_and(|(_, ext)| !ext.contains(['*', '?', '[', '\\']))
        {
            return Err(EvalError::Embed(
                "extension not fully specified; type argument required".to_owned(),
            ));
        }

        let mut matched = glob_files(self.fs, self.module_root, base_dir, &segments)?;
        matched.sort_by(|left, right| left.0.cmp(&right.0));

        if matched.is_empty() && !spec.allow_empty_glob {
            return Err(EvalError::Embed(format!(
                "no matches for glob pattern {pattern:?}"
            )));
        }

        let mut files = MaterializedStruct::new();
        files.fields.reserve(matched.len());
        for (name, path) in matched {
            let data = self.fs.read_bytes(&path).map_err(|e| embed_io(&name, e))?;
            let kind = infer_embed_kind(&path, spec.kind.as_deref())?;
            files = files.with_field(name, decode_embed_bytes(data, kind)?);
        }
        Ok(MaterializedValue::Struct(files))
    }
}

#[derive(Debug, Clone, Copy)]
enum EmbedKind {
    Json,
    Yaml,
    Jsonl,
    Text,
    Binary,
}

fn embed_io(name: &str, error: VfsError) -> EvalError {
    let reason = match error.kind {
        VfsErrorKind::NotFound => "no such file or directory",
        VfsErrorKind::PermissionDenied => "permission denied",
        _ => &error.message,
    };
    EvalError::Embed(format!("open {name}: {reason}"))
}

fn validate_relative_embed_spec(rel: &str) -> Result<(), EvalError> {
    // CUE attributes use slash-separated paths on every platform.
    let clean = clean_unix(rel);
    if clean != rel {
        return Err(EvalError::Embed(format!(
            "path not normalized, use {clean:?} instead"
        )));
    }
    let mut components = Path::new(rel).components();
    if matches!(
        components.next(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return Err(EvalError::Embed(
            "only relative files are allowed".to_owned(),
        ));
    }
    if Path::new(rel)
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(EvalError::Embed(
            "cannot refer to parent directory".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_embed_path<F: FileSystem>(
    fs: &F,
    base_dir: &Path,
    rel: &str,
    module_root: &Path,
) -> Result<PathBuf, EvalError> {
    validate_relative_embed_spec(rel)?;
    let full = lexical_normalize(&base_dir.join(rel));
    if module_relative(module_root, &full).is_none() {
        return Err(EvalError::Embed(format!(
            "path {rel:?} escapes module root"
        )));
    }
    if crosses_nested_module(fs, base_dir, &full) {
        return Err(EvalError::Embed(format!(
            "cannot embed file {rel:?}: in different module"
        )));
    }
    Ok(full)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(Component::Normal(_)) = parts.last() {
                    parts.pop();
                } else if !matches!(
                    parts.last(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    parts.push(component);
                }
            }
            _ => parts.push(component),
        }
    }
    parts.into_iter().collect()
}

fn module_relative(module_root: &Path, target: &Path) -> Option<PathBuf> {
    let root_norm = lexical_normalize(module_root);
    let target_norm = lexical_normalize(target);
    target_norm
        .strip_prefix(&root_norm)
        .ok()
        .map(Path::to_path_buf)
}

fn crosses_nested_module<F: FileSystem>(fs: &F, base_dir: &Path, target: &Path) -> bool {
    let base_norm = lexical_normalize(base_dir);
    let target_norm = lexical_normalize(target);
    let mut current = target_norm.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        if dir == base_norm || !dir.starts_with(&base_norm) {
            break;
        }
        if fs.exists(&dir.join("cue.mod")) {
            return true;
        }
        current = dir.parent().map(Path::to_path_buf);
    }
    false
}

fn infer_embed_kind(path: &Path, explicit: Option<&str>) -> Result<EmbedKind, EvalError> {
    if let Some(kind) = explicit {
        return match kind {
            "json" => Ok(EmbedKind::Json),
            "yaml" | "yml" => Ok(EmbedKind::Yaml),
            "jsonl" | "ndjson" => Ok(EmbedKind::Jsonl),
            "text" => Ok(EmbedKind::Text),
            "binary" => Ok(EmbedKind::Binary),
            other => Err(EvalError::Embed(format!(
                "encoding {other:?} not (yet) supported"
            ))),
        };
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("json") => Ok(EmbedKind::Json),
        Some("yaml" | "yml") => Ok(EmbedKind::Yaml),
        Some("jsonl" | "ndjson") => Ok(EmbedKind::Jsonl),
        Some("txt") => Ok(EmbedKind::Text),
        Some("cue") => Err(EvalError::Embed(
            "encoding \"cue\" not (yet) supported".to_owned(),
        )),
        Some(ext) => Err(EvalError::Embed(format!("unknown file extension .{ext}"))),
        None => Err(EvalError::Embed("no file extension".to_owned())),
    }
}

fn decode_embed_bytes(bytes: Vec<u8>, kind: EmbedKind) -> Result<MaterializedValue, EvalError> {
    match kind {
        EmbedKind::Text => String::from_utf8(bytes)
            .map(MaterializedValue::string)
            .map_err(|e| EvalError::Embed(format!("text file is not valid UTF-8: {e}"))),
        EmbedKind::Binary => Ok(MaterializedValue::bytes(bytes)),
        EmbedKind::Json => json_fmt::unmarshal_json(decode_source(&bytes).as_bytes())
            .map_err(|e| EvalError::Embed(format!("JSON parse error: {e}"))),
        EmbedKind::Yaml => yaml::unmarshal_yaml(decode_source(&bytes).as_bytes())
            .map_err(|e| EvalError::Embed(format!("YAML parse error: {e}"))),
        EmbedKind::Jsonl => json_fmt::unmarshal_json_stream(decode_source(&bytes).as_bytes())
            .map_err(|e| EvalError::Embed(format!("JSONL parse error: {e}"))),
    }
}

pub(crate) fn materialized_to_hir_expr(
    value: &MaterializedValue,
    span: Span,
    hir: &mut HirArena,
) -> HirExprId {
    match value {
        MaterializedValue::Null => hir.alloc_expr(HirExpr::Null(span)),
        MaterializedValue::Bool(Some(flag)) => hir.alloc_expr(HirExpr::Bool { value: *flag, span }),
        MaterializedValue::Int(Some(n)) => hir.alloc_expr(HirExpr::Int {
            value: n.clone(),
            span,
        }),
        MaterializedValue::Float(Some(f)) => hir.alloc_expr(HirExpr::Float {
            value: f.clone(),
            span,
        }),
        MaterializedValue::String(Some(s)) => {
            let id = hir.intern_str(s);
            hir.alloc_expr(HirExpr::String { value: id, span })
        }
        MaterializedValue::Bytes(Some(b)) => {
            let byte_span = hir.alloc_bytes(b);
            hir.alloc_expr(HirExpr::Bytes {
                value: byte_span,
                span,
            })
        }
        MaterializedValue::List(list) => {
            let elem_ids: Vec<HirExprId> = list
                .elements
                .iter()
                .map(|elem| materialized_to_hir_expr(elem, span, hir))
                .collect();
            let elems = hir.alloc_expr_list(elem_ids);
            hir.alloc_expr(HirExpr::List {
                elems,
                ellipsis: None,
                closed_hash: false,
                open_by_default: false,
                span,
            })
        }
        MaterializedValue::Struct(st) => {
            let mut fields = Vec::with_capacity(st.fields.len());
            let mut decls = Vec::with_capacity(st.fields.len());
            for (key, (_meta, child)) in &st.fields {
                let child_expr = materialized_to_hir_expr(child, span, hir);
                let label = hir
                    .interner_mut()
                    .intern_label(key, LabelKind::Regular, None);
                let conjuncts = hir.alloc_field_conjuncts([HirFieldConjunct {
                    value: child_expr,
                    constraint: FieldConstraint::None,
                    attrs: IdxRange::empty(),
                    module: None,
                    span,
                }]);
                let conjunct_id = conjuncts.iter().next();
                let field_id = hir.alloc_field(HirField {
                    label,
                    binds_in_scope: false,
                    constraint: FieldConstraint::None,
                    conjuncts,
                    attrs: IdxRange::empty(),
                    span,
                });
                fields.push(field_id);
                if let Some(cid) = conjunct_id {
                    decls.push(hir.alloc_decl(HirDecl::Field {
                        field: field_id,
                        conjunct: cid,
                    }));
                }
            }
            let fields_range = hir.alloc_field_list(fields);
            let decls_range = hir.alloc_decl_list(decls);
            let struct_id = hir.alloc_struct(HirStruct {
                fields: fields_range,
                dynamic_fields: IdxRange::empty(),
                patterns: IdxRange::empty(),
                ellipses: IdxRange::empty(),
                lets: IdxRange::empty(),
                aliases: IdxRange::empty(),
                embeddings: IdxRange::empty(),
                comprehensions: IdxRange::empty(),
                attrs: IdxRange::empty(),
                decls: decls_range,
                closed_hash: false,
                has_ellipsis: false,
                span,
            });
            hir.alloc_expr(HirExpr::Struct { struct_id, span })
        }
        _ => hir.alloc_expr(HirExpr::Bottom(span)),
    }
}

/// Advance the set of matching pattern positions once per path component.
/// A recursive ** can consume a directory or match zero components. Keeping
/// both options active avoids revisiting subtrees for overlapping matches.
fn glob_files<F: FileSystem>(
    fs: &F,
    module_root: &Path,
    base_dir: &Path,
    segments: &[&str],
) -> Result<Vec<(String, PathBuf)>, EvalError> {
    type Positions = SmallVec<[usize; 4]>;
    let mut matches = Vec::new();
    if !fs.is_dir(base_dir) {
        return Ok(matches);
    }
    let mut pending = vec![(
        base_dir.to_owned(),
        String::new(),
        Positions::from_slice(&[0]),
    )];
    while let Some((dir, prefix, active)) = pending.pop() {
        let entries = fs
            .read_dir(&dir)
            .map_err(|e| embed_io(&dir.to_string_lossy(), e))?;
        for entry in entries {
            let name = &entry.file_name;
            if name == "cue.mod" {
                continue;
            }
            let mut next = Positions::new();
            let mut is_match = false;
            for &start in &active {
                let mut i = start;
                if segments[i] == "**" {
                    if !name.starts_with('.') {
                        next.push(i);
                    }
                    while segments.get(i) == Some(&"**") {
                        i += 1;
                    }
                    if i == segments.len() {
                        is_match |= !name.starts_with('.');
                        continue;
                    }
                }
                let part = segments[i];
                if name.starts_with('.') && !part.starts_with('.') {
                    continue;
                }
                if match_unix(part, name).map_err(|e| EvalError::Embed(e.message))? {
                    if i + 1 == segments.len() {
                        is_match = true;
                    } else {
                        next.push(i + 1);
                    }
                }
            }
            if next.is_empty() && !is_match || module_relative(module_root, &entry.path).is_none() {
                continue;
            }
            if entry.is_dir {
                if !next.is_empty() && !fs.exists(&entry.path.join("cue.mod")) {
                    next.sort_unstable();
                    next.dedup();
                    pending.push((entry.path, format!("{prefix}{name}/"), next));
                }
            } else if is_match && (entry.is_file || fs.is_file(&entry.path)) {
                matches.push((format!("{prefix}{name}"), entry.path));
            }
        }
    }
    Ok(matches)
}

/// Splits a CUE attribute body at top-level commas outside strings and delimiters.
fn split_attribute_arguments(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'#' | b'"' | b'\'' => {
                index = end_of_cue_string(body, index);
            }
            b'[' | b'{' | b'(' => {
                depth += 1;
            }
            b']' | b'}' | b')' => {
                depth = depth.saturating_sub(1);
            }
            b',' if depth == 0 => {
                args.push(&body[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    args.push(&body[start..]);
    args
}

fn end_of_cue_string(body: &str, start: usize) -> usize {
    let bytes = body.as_bytes();
    let mut hashes = 0usize;
    while start + hashes < bytes.len() && bytes[start + hashes] == b'#' {
        hashes += 1;
    }
    let open = start + hashes;
    if open >= bytes.len() || (bytes[open] != b'"' && bytes[open] != b'\'') {
        return start;
    }
    let quote = bytes[open] as char;
    let closing = format!("{quote}{}", "#".repeat(hashes));
    let mut pos = open + 1;
    while pos < bytes.len() {
        if hashes == 0 && bytes[pos] == b'\\' {
            pos += 2;
            continue;
        }
        if bytes[pos..].starts_with(closing.as_bytes()) {
            return pos + closing.len() - 1;
        }
        pos += 1;
    }
    bytes.len().saturating_sub(1)
}

fn unquote_attribute_value(value: &str) -> String {
    rscue_parser::unquote_string(value).unwrap_or_else(|_| value.to_owned())
}

#[cfg(test)]
mod tests {
    use rscue_core::MemoryFileSystem;
    use rscue_export::{Exporter, JsonExporter, JsonOptions};

    use crate::{CueEvaluator, EvalOptions};

    fn eval_json(fs: MemoryFileSystem, dir: &str) -> Result<String, crate::EvalError> {
        let evaluator = CueEvaluator::new();
        let out = evaluator.eval_fs(fs, std::path::Path::new(dir), &[], &EvalOptions::default())?;
        if out.has_errors() {
            return Err(crate::EvalError::Embed(format!("{:?}", out.diagnostics)));
        }
        Ok(
            JsonExporter::new(JsonOptions::compact().with_trailing_newline(false))
                .export_to_string(&out.value)
                .expect("json export"),
        )
    }

    #[test]
    fn embed_single_files_json_yaml_jsonl_text_binary() {
        let fs = MemoryFileSystem::new()
            .with_file("/proj/cue.mod/module.cue", "module: \"example.com/proj\"\nlanguage: version: \"v0.18.0\"\n")
            .with_file(
                "/proj/main.cue",
                "@extern(embed)\npackage proj\n\nj: _ @embed(file=data/cfg.json)\ny: _ @embed(file=data/cfg.yaml)\nl: _ @embed(file=\"data/items.jsonl\")\nt: string @embed(file=\"notes.txt\")\nb: bytes @embed(file=raw.dat, type=binary)\n",
            )
            .with_file("/proj/data/cfg.json", r#"{"port": 8080, "ok": true}"#)
            .with_file("/proj/data/cfg.yaml", "name: api\ncount: 3\n")
            .with_file("/proj/data/items.jsonl", "{\"id\":1}\n{\"id\":2}\n")
            .with_file("/proj/notes.txt", "hello embed")
            .with_file("/proj/raw.dat", [0x01u8, 0x02, 0xff]);

        let json = eval_json(fs, "/proj").expect("embed eval succeeds");
        assert_eq!(
            json,
            r#"{"j":{"port":8080,"ok":true},"y":{"name":"api","count":3},"l":[{"id":1},{"id":2}],"t":"hello embed","b":"AQL/"}"#
        );
    }

    #[test]
    fn embed_globs_and_allow_empty_and_nested_module_exclusion() {
        let fs = MemoryFileSystem::new()
            .with_file("/proj/cue.mod/module.cue", "module: \"example.com/proj\"\nlanguage: version: \"v0.18.0\"\n")
            .with_file(
                "/proj/main.cue",
                "@extern(embed)\npackage proj\n\nflat: _ @embed(glob=\"files/*.json\")\nrec: _ @embed(glob=\"tree/**/*.json\")\nempty: _ @embed(glob=\"none/*.json\", allowEmptyGlob)\n",
            )
            .with_file("/proj/files/b.json", "2")
            .with_file("/proj/files/a.json", "1")
            .with_file("/proj/tree/top.json", "10")
            .with_file("/proj/tree/sub/deep.json", "20")
            .with_file("/proj/tree/nested/cue.mod/module.cue", "module: \"example.com/sub\"\n")
            .with_file("/proj/tree/nested/ignored.json", "999");

        let json = eval_json(fs, "/proj").expect("glob eval succeeds");
        assert_eq!(
            json,
            r#"{"flat":{"files/a.json":1,"files/b.json":2},"rec":{"tree/sub/deep.json":20,"tree/top.json":10},"empty":{}}"#
        );
    }

    #[test]
    fn embed_globs_respect_dot_components_and_overlapping_recursive_matches() {
        let fs = MemoryFileSystem::new()
            .with_file(
                "/proj/main.cue",
                r#"@extern(embed)
package proj
visible: _ @embed(glob="**/**/*.json")
hidden: _ @embed(glob="**/.*.json")
dir: _ @embed(glob=".secrets/*.json")
unicode: _ @embed(file="数据/į,sample.json")
"#,
            )
            .with_file("/proj/ok.json", "1")
            .with_file("/proj/.hidden.json", "2")
            .with_file("/proj/nested/.dot.json", "3")
            .with_file("/proj/.secrets/hidden.json", "4")
            .with_file("/proj/数据/į,sample.json", "5");
        assert_eq!(
            eval_json(fs, "/proj").unwrap(),
            r#"{"visible":{"ok.json":1,"数据/į,sample.json":5},"hidden":{".hidden.json":2,"nested/.dot.json":3},"dir":{".secrets/hidden.json":4},"unicode":5}"#
        );
    }

    #[test]
    fn same_embed_body_needs_its_own_file_declaration() {
        let fs = MemoryFileSystem::new()
            .with_file(
                "/proj/a.cue",
                "@extern(embed)\npackage proj\nv: _ @embed(file=x.json)\n",
            )
            .with_file("/proj/b.cue", "package proj\nv: _ @embed(file=x.json)\n")
            .with_file("/proj/x.json", "7");
        let out = CueEvaluator::new()
            .eval_fs(
                fs,
                std::path::Path::new("/proj"),
                &[],
                &EvalOptions::default(),
            )
            .unwrap();
        assert!(out.has_errors());
        assert_eq!(out.diagnostics.len(), 1);
        let error = &out.diagnostics[0];
        assert!(error.message.contains("@extern(embed)"));
        let span = error.primary_span().unwrap();
        use rscue_core::{SourceFile, SourceMap};
        assert_eq!(
            out.source_map.get_file(span.file).unwrap().path(),
            "/proj/b.cue"
        );
        assert_eq!(span.start as usize, "package proj\nv: _ ".len());
    }

    #[test]
    fn embed_collects_parse_path_and_io_errors_in_source_order() {
        let src = r#"@extern(embed)
package proj
a: _ @embed()
b: _ @embed(file=x.json,glob=*.json)
c: _ @embed(file="./x.json")
d: _ @embed(glob="*.*",allowEmptyGlob)
e: _ @embed(glob="bad[",type=text)
f: _ @embed(file=x.json)
"#;
        let fs = MemoryFileSystem::new().with_file("/proj/main.cue", src);
        let out = CueEvaluator::new()
            .eval_fs(
                fs,
                std::path::Path::new("/proj"),
                &[],
                &EvalOptions::default(),
            )
            .unwrap();
        assert!(out.has_errors());
        let actual = out
            .diagnostics
            .iter()
            .map(|d| (d.primary_span().unwrap().start as usize, d.message.as_str()))
            .collect::<Vec<_>>();
        let messages = [
            "@embed: attribute must have file or glob field",
            "@embed: attribute cannot have both file and glob field",
            "@embed: path not normalized, use \"x.json\" instead",
            "@embed: extension not fully specified; type argument required",
            "@embed: invalid glob pattern \"bad[\": syntax error in pattern",
            "@embed: open x.json: no such file or directory",
        ];
        let expected = src
            .match_indices("@embed")
            .map(|(i, _)| i)
            .zip(messages)
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn embed_errors_on_missing_extern_or_empty_glob_or_parent_escape() {
        let fs_no_extern = MemoryFileSystem::new()
            .with_file("/proj/main.cue", "package proj\nx: _ @embed(file=a.json)\n")
            .with_file("/proj/a.json", "1");
        let err = eval_json(fs_no_extern, "/proj").unwrap_err().to_string();
        assert!(err.contains("@extern(embed)"), "got: {err}");

        let fs_empty_glob = MemoryFileSystem::new().with_file(
            "/proj/main.cue",
            "@extern(embed)\npackage proj\nx: _ @embed(glob=\"*.json\")\n",
        );
        let err = eval_json(fs_empty_glob, "/proj").unwrap_err().to_string();
        assert!(err.contains("no matches for glob pattern"), "got: {err}");

        let fs_escape = MemoryFileSystem::new()
            .with_file("/proj/cue.mod/module.cue", "module: \"example.com/proj\"\n")
            .with_file(
                "/proj/main.cue",
                "@extern(embed)\npackage proj\nx: _ @embed(file=\"../secret.json\")\n",
            )
            .with_file("/secret.json", "1");
        let err = eval_json(fs_escape, "/proj").unwrap_err().to_string();
        assert!(
            err.contains("cannot refer to parent directory"),
            "got: {err}"
        );
    }
}
