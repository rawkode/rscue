//! Input target resolution, JSON/YAML data ingestion, schema evaluation, and multi-root batching.

use std::fmt::Write as _;

mod documents;
mod inputs;
pub(crate) use inputs::checked_inputs;
pub use inputs::classify_inputs;
mod interpret;
mod origins;
mod protobuf;
pub(crate) mod stdin;
use std::path::{Path, PathBuf};

use rscue_core::{
    Diagnostic, FileSystem, InMemorySourceMap, MaterializedValue, OsFileSystem, Severity,
    SourceMap, VecDiagnosticSink, rawarg,
};
use rscue_evaluator::{CueEvaluator, EvalOptions, EvalOutput, EvaluatedValue};
use rscue_loader::{
    CuePackageLoader, DefaultCueLoader, LoadResult, LoadedFile, LoadedPackage, PackageLoader,
    ScannedFileHeader,
};
use rscue_stdlib::json_fmt::{parse_json, parse_json_stream};
use rscue_stdlib::yaml::parse_yaml_for_merge;

use crate::args::PlacementArgs;
use crate::commands::placement::Placement;
use crate::error::{CliError, json_error};
use crate::traits::CliContext;

/// Non-CUE data file formats supported alongside CUE packages/files.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DataFormat {
    Binary,
    Text,
    Json,
    JsonLines,
    Toml,
    Yaml,
}

/// A non-CUE data input file discovered from CLI positional arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataFileSpec {
    pub path: PathBuf,
    pub format: DataFormat,
}

/// Single decoded data document with its original input path.
#[derive(Clone, Debug)]
pub struct DataDocument {
    pub path: PathBuf,
    pub doc_index: usize,
    pub value: MaterializedValue,
}

impl DataDocument {
    pub fn display_name(&self) -> String {
        if self.doc_index == 0 {
            rawarg::decode(self.path.as_os_str()).into_owned()
        } else {
            format!(
                "{}#{}",
                rawarg::decode(self.path.as_os_str()),
                self.doc_index + 1
            )
        }
    }
}

/// Partitioned CLI positional inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassifiedInputs {
    pub cue_targets: Vec<String>,
    pub data_files: Vec<DataFileSpec>,
}

/// Retained data for mapping validation errors to the decoded input file.
/// JSONL uses the streaming path and never retains the entire file here.
#[derive(Debug)]
pub struct OriginalInput {
    pub format: DataFormat,
    pub source: String,
    /// Document number and its path after `-l` and `--list` placement.
    pub placements: Vec<(usize, String)>,
}

impl OriginalInput {
    pub fn new(format: DataFormat, source: String) -> Self {
        Self {
            format,
            source,
            placements: Vec::new(),
        }
    }
}

/// Output of loading & evaluating one or more CUE targets / expressions / data documents.
#[derive(Debug)]
pub struct EvalBatch {
    /// Each entry is `(label_or_import_path, evaluated_value)`.
    pub items: Vec<(String, EvaluatedValue)>,
    /// Diagnostics collected during loading, parsing, lowering, and evaluation.
    pub diagnostics: Vec<Diagnostic>,
    /// Source map covering all loaded `.cue` and synthesized data files.
    pub source_map: InMemorySourceMap,
    /// Original non-streaming documents for mapping failed values to input locations.
    pub original_inputs: std::collections::BTreeMap<String, OriginalInput>,
}

/// Execution configuration for target resolution and evaluation.
#[derive(Clone, Debug)]
pub struct EvalRequest<'a> {
    pub inputs: &'a [String],
    pub eval_options: &'a EvalOptions,
    pub expressions: &'a [String],
    pub schemas: &'a [String],
    /// When `true` (`vet`), each non-CUE document is validated independently instead of merging.
    pub independent_data_docs: bool,
    /// When `true` (`vet`), reject data files passed without a `.cue` file or `-d` schema.
    pub require_schema_for_data: bool,
}

/// Parse a data file into documents. Binary inputs bypass Unicode decoding.
pub fn parse_data_file<F: FileSystem>(
    work_dir: &Path,
    spec: &DataFileSpec,
    fs: &F,
) -> Result<Vec<DataDocument>, CliError> {
    let resolved = if spec.path.is_absolute() {
        spec.path.clone()
    } else {
        work_dir.join(&spec.path)
    };
    let error = |e: rscue_core::VfsError| CliError::DataParse {
        path: spec.path.clone(),
        message: e.to_string(),
    };
    let value = match spec.format {
        DataFormat::Binary => {
            MaterializedValue::Bytes(Some(fs.read_bytes(&resolved).map_err(error)?))
        }
        DataFormat::Text => MaterializedValue::string(fs.read_source(&resolved).map_err(error)?),
        _ => return parse_data_text(spec, &fs.read_source(&resolved).map_err(error)?),
    };
    Ok(vec![DataDocument {
        path: spec.path.clone(),
        doc_index: 0,
        value,
    }])
}

fn parse_data_text(spec: &DataFileSpec, src: &str) -> Result<Vec<DataDocument>, CliError> {
    let invalid = |e: rscue_core::ValidatorError| CliError::DataParse {
        path: spec.path.clone(),
        message: e.to_string(),
    };
    let invalid_json = |e| json_error(&spec.path, src, 0, e);
    let values = match spec.format {
        DataFormat::Text | DataFormat::Binary => {
            unreachable!("handled before parsing structured data")
        }
        DataFormat::Json => vec![parse_json(src).map_err(invalid_json)?],
        DataFormat::JsonLines => parse_json_stream(src).map_err(invalid_json)?,
        DataFormat::Toml => {
            vec![rscue_stdlib::pkg::encoding_toml::unmarshal(src.as_bytes()).map_err(invalid)?]
        }
        DataFormat::Yaml => parse_yaml_for_merge(src.as_bytes()).map_err(invalid)?,
    };
    Ok(values
        .into_iter()
        .enumerate()
        .map(|(doc_index, value)| DataDocument {
            path: spec.path.clone(),
            doc_index,
            value,
        })
        .collect())
}

/// Converts a [`MaterializedValue`] into a standalone CUE source file string.
pub fn materialized_to_cue_file(val: &MaterializedValue, package_name: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(pkg) = package_name
        && !pkg.is_empty()
    {
        let _ = writeln!(out, "package {pkg}");
    }
    match val {
        MaterializedValue::Struct(st) if !st.fields.is_empty() => {
            for (label, (_, child)) in &st.fields {
                write_cue_label_name(label, &mut out);
                out.push_str(": ");
                write_cue_expr(child, 0, &mut out);
                out.push('\n');
            }
        }
        _ => {
            write_cue_expr(val, 0, &mut out);
            out.push('\n');
        }
    }
    out
}

/// Converts a [`MaterializedValue`] into a CUE expression string (structs keep `{ ... }`).
pub fn materialized_to_cue_expr(val: &MaterializedValue) -> String {
    let mut out = String::new();
    write_cue_expr(val, 0, &mut out);
    out
}

fn write_cue_expr(val: &MaterializedValue, indent: usize, out: &mut String) {
    match val {
        MaterializedValue::Top => out.push('_'),
        MaterializedValue::Null => out.push_str("null"),
        MaterializedValue::Disjunction { variants, .. } => {
            for (index, variant) in variants.iter().enumerate() {
                if index > 0 {
                    out.push_str(" | ");
                }
                if variant.is_default {
                    out.push('*');
                }
                let nested = matches!(variant.value, MaterializedValue::Disjunction { .. });
                if nested {
                    out.push('(');
                }
                write_cue_expr(&variant.value, indent, out);
                if nested {
                    out.push(')');
                }
            }
        }
        MaterializedValue::Bool(Some(true)) => out.push_str("true"),
        MaterializedValue::Bool(Some(false)) => out.push_str("false"),
        MaterializedValue::Int(Some(i)) => {
            let _ = write!(out, "{i}");
        }
        MaterializedValue::Float(Some(f)) => {
            let decimal = f.as_bigdecimal();
            match decimal.fractional_digit_count().cmp(&0) {
                std::cmp::Ordering::Less => {
                    let _ = write!(out, "{decimal:E}");
                }
                std::cmp::Ordering::Equal => {
                    let _ = write!(out, "{decimal}e0");
                }
                std::cmp::Ordering::Greater => {
                    let _ = write!(out, "{decimal}");
                }
            }
        }
        MaterializedValue::String(Some(s)) => write_cue_quoted_string(s, out),
        MaterializedValue::Bytes(Some(bytes)) => write_cue_bytes_literal(bytes, out),
        MaterializedValue::List(list) => {
            out.push('[');
            for (idx, elem) in list.elements.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_cue_expr(elem, indent, out);
            }
            out.push(']');
        }
        MaterializedValue::Struct(st) => {
            if st.fields.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let child_indent = indent + 4;
            for (label, (_, child)) in &st.fields {
                for _ in 0..child_indent {
                    out.push(' ');
                }
                write_cue_label_name(label, out);
                out.push_str(": ");
                write_cue_expr(child, child_indent, out);
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push('}');
        }
        _ => out.push('_'),
    }
}

fn write_cue_label_name(label: &str, out: &mut String) {
    if is_safe_cue_regular_ident(label) {
        out.push_str(label);
    } else {
        write_cue_quoted_string(label, out);
    }
}

fn is_safe_cue_regular_ident(s: &str) -> bool {
    if matches!(
        s,
        "package"
            | "import"
            | "if"
            | "for"
            | "in"
            | "let"
            | "try"
            | "else"
            | "otherwise"
            | "fallback"
            | "true"
            | "false"
            | "null"
            | "bool"
            | "int"
            | "float"
            | "number"
            | "string"
            | "bytes"
            | "div"
            | "mod"
            | "quo"
            | "rem"
            | "and"
            | "or"
            | "_"
    ) {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn write_cue_quoted_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if c.is_control() || matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}' | '\u{007f}') => {
                let code = c as u32;
                if code <= 0xffff {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let _ = write!(out, "\\U{code:08x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_cue_bytes_literal(bytes: &[u8], out: &mut String) {
    out.push('\'');
    for &b in bytes {
        match b {
            b'\'' => out.push_str("\\'"),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out.push('\'');
}

/// Evaluates CLI inputs using [`DefaultCueLoader`] on the OS filesystem.
pub fn execute_eval_request(
    ctx: &mut CliContext<'_>,
    req: &EvalRequest<'_>,
) -> Result<EvalBatch, CliError> {
    evaluate_os(ctx, req, None, Output::Collect)
}

/// Keep the package graph only for definition output that needs source
/// constraints. The first data_count files of the root are input records.
pub(crate) struct DefinitionInputs {
    pub graph: LoadResult,
    pub data_count: usize,
}

pub(crate) fn execute_definition_request(
    ctx: &mut CliContext<'_>,
    req: &EvalRequest<'_>,
    placement: Option<&PlacementArgs>,
) -> Result<(EvalBatch, Option<DefinitionInputs>), CliError> {
    let mut inputs = None;
    let placement = placement
        .map(|p| Placement::for_evaluation(p, !req.schemas.is_empty()))
        .transpose()?
        .flatten();
    let batch = evaluate_os(
        ctx,
        req,
        placement.as_ref(),
        Output::Definition(&mut inputs),
    )?;
    Ok((batch, inputs))
}

/// Evaluates CLI inputs over an arbitrary [`FileSystem`] (useful for `MemoryFileSystem` unit tests).
pub fn execute_eval_request_with_fs<F: FileSystem>(
    ctx: &mut CliContext<'_>,
    fs: &F,
    evaluator: &CueEvaluator,
    req: &EvalRequest<'_>,
) -> Result<EvalBatch, CliError> {
    evaluate_inputs(
        ctx,
        fs,
        CuePackageLoader::with_offline_fs(fs),
        evaluator,
        req,
        None,
        Output::Collect,
    )
}

// Only invalid documents retain a source. When collecting all errors, a
// location improvement for one record must not short-circuit later records.
#[derive(PartialEq, Eq)]
pub(crate) enum ValidationAction {
    Discard,
    Retain,
}
pub(crate) use origins::ValidationInput;
type ValidationVisitor<'a> =
    dyn FnMut(&EvaluatedValue, Option<ValidationInput<'_>>) -> ValidationAction + Send + 'a;

enum Output<'a, 'b> {
    Collect,
    Validate(&'a mut ValidationVisitor<'b>),
    Definition(&'a mut Option<DefinitionInputs>),
}

/// Keep the streaming path for independent documents. Explicit placement
/// groups records within each input before unifying them with the package.
pub(crate) fn evaluate_command(
    ctx: &mut CliContext<'_>,
    req: &EvalRequest<'_>,
    flags: &PlacementArgs,
    visit: Option<&mut ValidationVisitor<'_>>,
) -> Result<EvalBatch, CliError> {
    let placement = Placement::for_evaluation(flags, !req.schemas.is_empty())?;
    let output = visit.map_or(Output::Collect, Output::Validate);
    evaluate_os(ctx, req, placement.as_ref(), output)
}

fn evaluate_os(
    ctx: &mut CliContext<'_>,
    req: &EvalRequest<'_>,
    placement: Option<&Placement>,
    output: Output<'_, '_>,
) -> Result<EvalBatch, CliError> {
    let evaluator = CueEvaluator::new();
    let uses_stdin = req.inputs.iter().any(|raw| inputs::uses_stdin(raw));
    if !uses_stdin {
        return evaluate_inputs(
            ctx,
            &OsFileSystem,
            DefaultCueLoader::default(),
            &evaluator,
            req,
            placement,
            output,
        );
    }
    use rscue_loader::{
        CueModFileParser, CueModuleRegistry, DefaultBuildFilter, FastHeaderScanner,
        UreqOciRegistryClient,
    };
    let fs = stdin::WithStdin::new(&ctx.work_dir);
    let loader = CuePackageLoader::new(
        CueModuleRegistry::new(
            &fs,
            CueModFileParser,
            UreqOciRegistryClient::default(),
            true,
        ),
        FastHeaderScanner,
        CueModFileParser,
        DefaultBuildFilter,
    );
    evaluate_inputs(ctx, &fs, loader, &evaluator, req, placement, output)
}

fn evaluate_inputs<F: FileSystem>(
    ctx: &mut CliContext<'_>,
    fs: &F,
    mut loader: impl PackageLoader,
    evaluator: &CueEvaluator,
    req: &EvalRequest<'_>,
    placement: Option<&Placement>,
    output: Output<'_, '_>,
) -> Result<EvalBatch, CliError> {
    let (mut visit, retain) = match output {
        Output::Collect => (None, None),
        Output::Validate(visit) => (Some(visit), None),
        Output::Definition(inputs) => (None, Some(inputs)),
    };
    // The CUE lexer takes UTF-8. Report the first invalid byte before passing
    // flags to it, even if that byte is inside a string literal or comment.
    for (flag, args) in [("--expression", req.expressions), ("--schema", req.schemas)] {
        for arg in args {
            if let Some(offset) = rawarg::first_escaped_byte(arg) {
                let prefix = &arg[..offset];
                let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
                let column = prefix.rsplit('\n').next().unwrap_or("").len() + 1;
                return Err(CliError::Plain(format!(
                    "illegal UTF-8 encoding:\n    {flag}:{line}:{column}"
                )));
            }
        }
    }
    let plan = inputs::Plan::read(&ctx.work_dir, req.inputs, fs).checked()?;
    let classified = plan.files;
    let work_dir = ctx.work_dir.clone();
    let interpret::Prepared {
        schemas,
        feeds,
        mut original_inputs,
    } = interpret::prepare(&work_dir, &classified.data_files, &plan.modes, fs)?;
    // A JSONL file is a data input even when its stream has zero values.
    let has_data = !feeds.is_empty();

    // Only CUE source files can use a build tag. Report a rejected tag
    // before asking for a schema when the inputs contain only data.
    if has_data
        && classified.cue_targets.is_empty()
        && schemas.is_empty()
        && let Some(tag) = req.eval_options.tags.first()
    {
        return Err(tag.unused_error().into());
    }

    if !req.schemas.is_empty() && !has_data {
        return Err(CliError::Plain(
            "-d/--schema flag requires non-CUE input files".to_string(),
        ));
    }
    if !req.schemas.is_empty() && classified.cue_targets.is_empty() && schemas.is_empty() {
        return Err(CliError::Plain(
            "-d/--schema flag specified without a schema".into(),
        ));
    }
    if req.require_schema_for_data
        && placement.is_none()
        && has_data
        && classified.cue_targets.is_empty()
        && schemas.is_empty()
        && req.schemas.is_empty()
    {
        return Err(CliError::Plain(
            "data files specified without a schema".to_string(),
        ));
    }

    let mut source_map = InMemorySourceMap::new();
    let mut loader_diags = VecDiagnosticSink::new();
    let mut options = req.eval_options.clone();
    options.load_options.use_working_module = true;
    options.input_forms.extend(plan.forms);
    let mut base_loaded = if classified.cue_targets.is_empty() {
        loader
            .validate_working_module(&ctx.work_dir)
            .map_err(|err| CliError::Plain(err.to_string()))?;
        let package = req
            .eval_options
            .package_name
            .as_ref()
            .filter(|name| !rawarg::has_escaped_bytes(name))
            .cloned();
        make_empty_loaded_result(package)
    } else {
        let refs: Vec<_> = classified.cue_targets.iter().map(String::as_str).collect();
        loader
            .load_args(
                &ctx.work_dir,
                &refs,
                &options.effective_load_options(),
                &mut source_map,
                &mut loader_diags,
            )
            .map_err(|err| {
                if err.is_plain() {
                    return CliError::Plain(err.to_string());
                }
                let mut diags = loader_diags.take();
                if diags.is_empty() {
                    diags.push(err.to_diagnostic());
                }
                let count = diags.len();
                let _ = ctx.emit_diagnostics(&diags, &source_map);
                CliError::Reported { count }
            })?
    };

    if !schemas.is_empty() {
        interpret::attach(&schemas, &mut base_loaded, &mut source_map)?;
    }
    if !has_data {
        let mut batch = eval_loaded_cue_only(
            fs,
            ctx,
            evaluator,
            &base_loaded,
            source_map,
            loader_diags.into_diagnostics(),
            &options,
            req.expressions,
        )?;
        if let Some(paths) = placement
            && visit.is_none()
            && !has_diagnostic_errors(&batch.diagnostics)
        {
            batch.items = batch
                .items
                .into_iter()
                .map(|(name, value)| paths.wrap_cue(value).map(|value| (name, value)))
                .collect::<Result<_, _>>()?;
        }
        if let Some(inputs) = retain
            && placement.is_none()
        {
            *inputs = Some(DefinitionInputs {
                graph: base_loaded,
                data_count: 0,
            });
        }
        return Ok(batch);
    }

    // Like Go CUE, reject ambiguous data targets before selecting a primary root.
    if base_loaded.roots.len() > 1 {
        return Err(CliError::Usage(
            "cannot combine data files with multiple packages; select a single package".into(),
        ));
    }

    let primary_idx = base_loaded
        .roots
        .first()
        .copied()
        .ok_or_else(|| CliError::Usage("no CUE package root loaded".to_string()))?;
    let pkg_name = base_loaded.packages[primary_idx]
        .package_name
        .clone()
        .or_else(|| options.package_name.clone())
        .filter(|name| !rawarg::has_escaped_bytes(name));

    if visit.is_none()
        && let (Some(requested), Some(actual)) = (
            &options.package_name,
            &base_loaded.packages[primary_idx].package_name,
        )
        && !actual.is_empty()
        && actual != "_"
        && requested != actual
    {
        return Err(CliError::Plain(format!(
            r#""package" flag clashes with existing package name ({requested} vs {actual})"#
        )));
    }
    // Interpret only explicitly qualified inputs. The schema must be
    // evaluated before a quoted integer or a byte string can be decoded.
    let prototype;
    let protobuf = if feeds.iter().any(|f| f.protobuf) {
        if classified.cue_targets.is_empty() && schemas.is_empty() {
            return Err(CliError::Plain(
                "no schema specified for protobuf interpretation.".into(),
            ));
        }
        let mut probe = options.clone();
        probe.concrete = false;
        probe.export_data_only = false;
        probe.skip_teardown = false;
        probe.expression = (!req.schemas.is_empty()).then(|| schema_expression(req.schemas));
        // The merged command can append files to the graph. Keep the
        // interpreter's view fixed for the entire stream.
        prototype = base_loaded.clone();
        let compiled = evaluator.compile_schema(&prototype, &mut source_map, fs, &probe)?;
        if has_diagnostic_errors(compiled.diagnostics()) {
            ctx.emit_diagnostics(compiled.diagnostics(), &source_map)?;
            return Err(CliError::Reported {
                count: compiled.diagnostics().len(),
            });
        }
        Some(protobuf::Decoder::new(compiled)?)
    } else {
        None
    };
    if let Some(paths) = placement {
        // Render each input separately, including an empty JSONL file.
        // --list places [] for such a file, which participates in unification.
        let schema_files = base_loaded.packages[primary_idx].files.len();
        for feed in feeds {
            let path = feed.path().to_owned();
            let schema = protobuf.as_ref().filter(|_| feed.protobuf);
            let group = feed.read(&work_dir, fs).collect::<Result<Vec<_>, _>>()?;
            let name = rawarg::decode(path.as_os_str()).into_owned();
            // A stream has no retained source, but the protobuf decoder
            // still needs the original document index and the placed path.
            let mut stream_paths = Vec::new();
            let placements = original_inputs
                .get_mut(&name)
                .map(|i| &mut i.placements)
                .or_else(|| schema.is_some().then_some(&mut stream_paths));
            let mut records = paths.records(&work_dir, group, placements)?;
            if let Some(schema) = schema {
                let original = original_inputs.get(&name);
                let placed = original.map_or(&stream_paths, |i| &i.placements);
                let mut decoder = schema.records();
                for ((_, value), (doc, prefix)) in records.iter_mut().zip(placed) {
                    decoder.decode(value, &path, *doc, original, prefix)?;
                }
            }
            let text = paths.render(&records, pkg_name.as_deref())?;
            let file_id = source_map.add_file(name, text);
            base_loaded.packages[primary_idx].files.push(LoadedFile {
                file_id,
                path,
                header: Default::default(),
            });
        }
        // As in the ordinary merge path, the input is the initial value
        // and the CUE declarations constrain it.
        base_loaded.packages[primary_idx]
            .files
            .rotate_left(schema_files);
        let mut batch = eval_loaded_cue_only(
            fs,
            ctx,
            evaluator,
            &base_loaded,
            source_map,
            loader_diags.into_diagnostics(),
            &options,
            req.expressions,
        )?;
        batch.original_inputs = original_inputs;
        if let Some(inputs) = retain {
            let data_count = base_loaded.packages[primary_idx].files.len() - schema_files;
            *inputs = Some(DefinitionInputs {
                graph: base_loaded,
                data_count,
            });
        }
        return Ok(batch);
    }

    let mut input = feeds.into_iter().flat_map(|feed| {
        let schema = protobuf.as_ref().filter(|_| feed.protobuf);
        let source = schema.and_then(|_| {
            let label = rawarg::decode(feed.path().as_os_str());
            original_inputs.get(label.as_ref())
        });
        let mut decoder = schema.map(protobuf::Decoder::records);
        feed.read(&work_dir, fs).map(move |entry| {
            let mut doc = entry?;
            if let Some(decoder) = &mut decoder {
                decoder.decode(&mut doc.value, &doc.path, doc.doc_index, source, "")?;
            }
            Ok::<_, CliError>(doc)
        })
    });
    let first = input.next().transpose()?;
    let empty = first.is_none();
    let documents = first.into_iter().map(Ok).chain(input);
    // With no records there is nothing to select or render. A named CUE
    // input still contributes its own value to ordinary eval and export.
    if empty && visit.is_none() && req.schemas.is_empty() {
        let standalone = classified.cue_targets.is_empty() && schemas.is_empty();
        let mut batch = eval_loaded_cue_only(
            fs,
            ctx,
            evaluator,
            &base_loaded,
            source_map,
            loader_diags.into_diagnostics(),
            &options,
            if standalone { &[] } else { req.expressions },
        )?;
        if standalone {
            batch.items.clear();
        }
        return Ok(batch);
    }

    // A schema referring to a field introduced by the data may require joint
    // lowering. Keep the source-based path for those unresolved references.
    options.skip_teardown = false;
    let selected = !req.schemas.is_empty() && (req.expressions.is_empty() || empty);
    if visit.is_some() || selected {
        let mut schema_options = options.clone();
        if !req.schemas.is_empty() {
            schema_options.expression = Some(schema_expression(req.schemas));
        }
        // The decoder and validator see exactly the same schema selection.
        // Reuse its immutable graph, keeping document arenas independent.
        let fresh;
        let schema = if let Some(decoder) = &protobuf {
            &decoder.compiled
        } else {
            fresh = evaluator.compile_schema(&base_loaded, &mut source_map, fs, &schema_options)?;
            &fresh
        };
        let invalid = has_diagnostic_errors(schema.diagnostics());
        // An explicit selector is resolved in the package's own scope.
        // Adding a document cannot repair a missing reference in it.
        if !invalid || selected || empty {
            let mut diagnostics = Diagnostics::new(loader_diags.into_diagnostics());
            diagnostics.extend(schema.diagnostics().to_vec());
            let mut items = Vec::new();
            if !invalid {
                schema.with_session(|session| -> Result<(), CliError> {
                    for entry in documents {
                        let doc = entry?;
                        let id = source_map.next_file_id();
                        let span = rscue_core::Span::new(id, 0, 0);
                        let value = session.validate(&doc.value, span);
                        if let Some(consume) = visit.as_deref_mut() {
                            let input = ValidationInput {
                                span,
                                sources: &source_map,
                                data: &doc.value,
                            };
                            if consume(&value, Some(input)) == ValidationAction::Discard {
                                continue;
                            }
                        } else {
                            items.push((doc.display_name(), value));
                        }
                        let actual = source_map
                            .add_file(doc.display_name(), materialized_to_cue_expr(&doc.value));
                        debug_assert_eq!(id, actual);
                    }
                    Ok(())
                })??;
            }
            return Ok(EvalBatch {
                original_inputs,
                items,
                diagnostics: diagnostics.items,
                source_map,
            });
        }
    }

    if !req.schemas.is_empty() {
        return eval_data_against_schemas(
            fs,
            ctx,
            evaluator,
            &base_loaded,
            source_map,
            loader_diags.into_diagnostics(),
            &options,
            req.schemas,
            req.expressions,
            documents,
            visit,
        );
    }

    if req.independent_data_docs {
        let mut all_items = Vec::new();
        let mut all_diags = Diagnostics::new(loader_diags.into_diagnostics());
        let mut batch_map = source_map;

        let mut doc_loaded = base_loaded;
        for entry in documents {
            let doc = entry?;
            let file = batch_map.next_file_id();
            inject_data_doc(
                &mut doc_loaded,
                primary_idx,
                &mut batch_map,
                &doc,
                pkg_name.as_deref(),
            );

            // Evaluate each record in the same data-first order as the
            // merged and precompiled paths, restoring the package afterwards.
            doc_loaded.packages[primary_idx].files.rotate_right(1);
            let batch = eval_loaded_cue_only(
                fs,
                ctx,
                evaluator,
                &doc_loaded,
                batch_map,
                Vec::new(),
                &options,
                req.expressions,
            )?;
            all_diags.extend(batch.diagnostics);
            batch_map = batch.source_map;
            // Only the injected file changes between independent evaluations.
            doc_loaded.packages[primary_idx].files.rotate_left(1);
            doc_loaded.packages[primary_idx].files.pop();
            for (expr, value) in batch.items {
                if let Some(consume) = &mut visit {
                    let input = ValidationInput {
                        span: rscue_core::Span::new(file, 0, 0),
                        sources: &batch_map,
                        data: &doc.value,
                    };
                    consume(&value, Some(input));
                } else {
                    let label = if req.expressions.is_empty() {
                        doc.display_name()
                    } else {
                        expr
                    };
                    all_items.push((label, value));
                }
            }
        }

        return Ok(EvalBatch {
            original_inputs,
            items: all_items,
            diagnostics: all_diags.items,
            source_map: batch_map,
        });
    }

    // Merge all data documents into the primary root package.
    let mut merged_loaded = base_loaded;
    let schema_files = merged_loaded.packages[primary_idx].files.len();
    for entry in documents {
        let doc = entry?;
        inject_data_doc(
            &mut merged_loaded,
            primary_idx,
            &mut source_map,
            &doc,
            pkg_name.as_deref(),
        );
    }

    // When combining data and CUE, the data is the initial value and
    // the package supplies the constraints. Keep each group in its own
    // order so streamed document order and field ordering are stable.
    merged_loaded.packages[primary_idx]
        .files
        .rotate_left(schema_files);
    let mut batch = eval_loaded_cue_only(
        fs,
        ctx,
        evaluator,
        &merged_loaded,
        source_map,
        loader_diags.into_diagnostics(),
        &options,
        req.expressions,
    )?;
    if let Some(inputs) = retain {
        let data_count = merged_loaded.packages[primary_idx].files.len() - schema_files;
        if data_count > 0 {
            *inputs = Some(DefinitionInputs {
                graph: merged_loaded,
                data_count,
            });
        }
    }
    batch.original_inputs = original_inputs;
    Ok(batch)
}

pub(crate) fn make_empty_loaded_result(package_name: Option<String>) -> LoadResult {
    let mut by_key = std::collections::BTreeMap::new();
    let key = "command-line-arguments".to_string();
    by_key.insert(key.clone(), 0);
    LoadResult {
        roots: vec![0],
        packages: vec![LoadedPackage {
            import_path: key,
            package_name,
            dir: PathBuf::from("."),
            module_root: None,
            module_path: None,
            module_version: None,
            files: Vec::new(),
            ignored_files: Vec::new(),
            orphaned_files: Vec::new(),
            stdlib_imports: Vec::new(),
            package_imports: Vec::new(),
            resolved_import_map: std::collections::BTreeMap::new(),
        }],
        by_key,
    }
}

fn inject_data_doc(
    loaded: &mut LoadResult,
    pkg_idx: usize,
    source_map: &mut InMemorySourceMap,
    doc: &DataDocument,
    pkg_name: Option<&str>,
) {
    let cue_src = materialized_to_cue_file(&doc.value, pkg_name);
    let label = doc.display_name();
    let file_id = source_map.add_file(label, cue_src);
    loaded.packages[pkg_idx].files.push(LoadedFile {
        file_id,
        path: doc.path.clone(),
        header: ScannedFileHeader::default(),
    });
}

/// Preserve emission order while suppressing repeated package diagnostics.
struct Diagnostics {
    items: Vec<Diagnostic>,
    seen: std::collections::HashSet<(rscue_core::Span, Severity, String)>,
}

impl Diagnostics {
    fn new(items: Vec<Diagnostic>) -> Self {
        let seen = items
            .iter()
            .map(|d| (d.span, d.severity, d.message.clone()))
            .collect();
        Self { items, seen }
    }

    fn extend(&mut self, src: Vec<Diagnostic>) {
        for d in src {
            if self.seen.insert((d.span, d.severity, d.message.clone())) {
                self.items.push(d);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_loaded_cue_only(
    fs: &impl FileSystem,
    ctx: &mut CliContext<'_>,
    evaluator: &CueEvaluator,
    loaded: &LoadResult,
    source_map: InMemorySourceMap,
    base_diags: Vec<Diagnostic>,
    eval_options: &EvalOptions,
    expressions: &[String],
) -> Result<EvalBatch, CliError> {
    let mut base_diags = Diagnostics::new(base_diags);
    if expressions.is_empty() {
        let out = run_eval_loaded(fs, ctx, evaluator, loaded, source_map, eval_options)?;
        base_diags.extend(out.diagnostics);
        return Ok(EvalBatch {
            original_inputs: Default::default(),
            items: out.roots,
            diagnostics: base_diags.items,
            source_map: out.source_map,
        });
    }

    let out = evaluator.eval_expressions(loaded, source_map, fs, eval_options, expressions)?;
    base_diags.extend(out.diagnostics);
    let items = out
        .roots
        .into_iter()
        .zip(expressions.iter().cycle())
        .map(|((_, value), label)| (label.clone(), value))
        .collect();
    Ok(EvalBatch {
        original_inputs: Default::default(),
        items,
        diagnostics: base_diags.items,
        source_map: out.source_map,
    })
}

fn schema_expression(schemas: &[String]) -> String {
    if let [only] = schemas {
        return only.clone();
    }
    schemas
        .iter()
        .map(|s| format!("({s})"))
        .collect::<Vec<_>>()
        .join(" & ")
}

#[allow(clippy::too_many_arguments)]
fn eval_data_against_schemas(
    fs: &impl FileSystem,
    ctx: &mut CliContext<'_>,
    evaluator: &CueEvaluator,
    base_loaded: &LoadResult,
    source_map: InMemorySourceMap,
    all_diags: Vec<Diagnostic>,
    eval_options: &EvalOptions,
    schemas: &[String],
    expressions: &[String],
    documents: impl Iterator<Item = Result<DataDocument, CliError>>,
    mut visit: Option<&mut ValidationVisitor<'_>>,
) -> Result<EvalBatch, CliError> {
    let mut all_diags = Diagnostics::new(all_diags);
    let schema_expr = schema_expression(schemas);

    let mut items = Vec::new();
    let mut batch_map = source_map;

    for entry in documents {
        let doc = entry?;
        let doc_expr = materialized_to_cue_expr(&doc.value);
        let combined = format!("({schema_expr}) & ({doc_expr})");
        let doc_opts = eval_options.clone().with_expr(combined);
        let doc_out = run_eval_loaded(fs, ctx, evaluator, base_loaded, batch_map, &doc_opts)?;
        all_diags.extend(doc_out.diagnostics);
        batch_map = doc_out.source_map;

        if expressions.is_empty() {
            if let Some(consume) = &mut visit {
                consume(&doc_out.value, None);
            } else {
                items.push((doc.display_name(), doc_out.value));
            }
        } else {
            // If the unified schema+doc evaluated to a top-level bottom, propagate it directly
            // with its original source span.
            if rscue_core::ValueView::is_bottom(&doc_out.value) {
                for expr in expressions {
                    items.push((expr.clone(), doc_out.value.clone()));
                }
                continue;
            }
            let doc_cue = evaluated_value_to_cue_top_level(&doc_out.value)?;
            for expr in expressions {
                let expr_opts = eval_options.clone().with_expr(expr.clone());
                let expr_out = match evaluator.eval_source_with_map(&doc_cue, &expr_opts, batch_map) {
                    Ok(out) => out,
                    Err(err) => {
                        let diag = err.to_diagnostic();
                        ctx.emit_diagnostics(&[diag], &InMemorySourceMap::new())?;
                        return Err(CliError::Reported { count: 1 });
                    }
                };
                batch_map = expr_out.source_map;
                all_diags.extend(expr_out.diagnostics);
                items.push((expr.clone(), expr_out.value));
            }
        }
    }

    Ok(EvalBatch {
        original_inputs: Default::default(),
        items,
        diagnostics: all_diags.items,
        source_map: batch_map,
    })
}

fn evaluated_value_to_cue_top_level(val: &EvaluatedValue) -> Result<String, CliError> {
    use rscue_core::{ValueKind, ValueView};
    use rscue_export::{CueExporter, CueOptions, Exporter};

    let field_exporter = CueExporter::new(
        CueOptions::all()
            .with_top_level_braces(true)
            .with_bottom_comments(false)
            .with_trailing_newline(false),
    );
    if val.kind() != ValueKind::Struct {
        return Ok(field_exporter.export_to_string(val)?);
    }

    let mut out = String::new();
    for i in 0..val.struct_len() {
        let Some((info, child)) = val.struct_field_ref(i) else {
            continue;
        };
        if info.label_kind != rscue_core::LabelKind::Regular || info.is_optional {
            continue;
        }
        write_cue_label_name(&info.label, &mut out);
        out.push_str(": ");
        let child_cue = field_exporter.export_to_string(child)?;
        out.push_str(&child_cue);
        out.push('\n');
    }
    Ok(out)
}

fn run_eval_loaded(
    fs: &impl FileSystem,
    ctx: &mut CliContext<'_>,
    evaluator: &CueEvaluator,
    loaded: &LoadResult,
    source_map: InMemorySourceMap,
    options: &EvalOptions,
) -> Result<EvalOutput, CliError> {
    match evaluator.eval_loaded_with_fs(loaded, source_map, VecDiagnosticSink::new(), fs, options) {
        Ok(out) => Ok(out),
        Err(rscue_evaluator::EvalError::InvalidTag { reason, .. }) => Err(CliError::Plain(reason)),
        Err(err) => {
            let diag = err.to_diagnostic();
            ctx.emit_diagnostics(&[diag], &InMemorySourceMap::new())?;
            Err(CliError::Reported { count: 1 })
        }
    }
}

/// Checks whether `batch.diagnostics` has any `Severity::Error` diagnostics.
pub fn has_diagnostic_errors(diags: &[Diagnostic]) -> bool {
    diags.iter().any(|d| d.severity == Severity::Error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::RichDiagnosticRenderer;
    use crate::output::BufferSink;
    use rscue_core::{MemoryFileSystem, ValueView};

    #[test]
    fn classify_inputs_handles_dirs_patterns_qualifiers_and_data_files() {
        let fs = MemoryFileSystem::new()
            .with_file("/repo/projects/rawkode.academy/env.cue", "package cuenv\n")
            .with_file("/repo/data.json", "{}")
            .with_file("/repo/cfg.yaml", "a: 1\n");

        // Empty defaults to "."
        let def = classify_inputs(Path::new("/repo"), &[], &fs);
        assert_eq!(def.cue_targets, vec!["."]);
        assert!(def.data_files.is_empty());

        // Directory with dot in name is NOT treated as data file
        let mixed = classify_inputs(
            Path::new("/repo"),
            &[
                "./projects/rawkode.academy".to_string(),
                "./projects/foo:cuenv".to_string(),
                "./...".to_string(),
                "a.cue".to_string(),
                "data.json".to_string(),
                "cfg.yaml".to_string(),
            ],
            &fs,
        );
        assert_eq!(
            mixed.cue_targets,
            vec![
                "./projects/rawkode.academy",
                "./projects/foo:cuenv",
                "./...",
                "a.cue",
            ]
        );
        assert_eq!(
            mixed.data_files,
            vec![
                DataFileSpec {
                    path: PathBuf::from("data.json"),
                    format: DataFormat::Json
                },
                DataFileSpec {
                    path: PathBuf::from("cfg.yaml"),
                    format: DataFormat::Yaml
                },
            ]
        );
    }

    #[test]
    fn mixed_cue_schema_and_json_yaml_evaluation_in_memory_fs() {
        let fs = MemoryFileSystem::new()
            .with_file(
                "/ws/schema.cue",
                "package cfg\n#Person: {\n    name: string\n    age: int & >=0\n}\n",
            )
            .with_file("/ws/good.json", r#"{"name": "Alice", "age": 30, "package": "ok"}"#)
            .with_file("/ws/bad.json", r#"{"name": "Bob", "age": -1}"#)
            .with_file("/ws/multi.yaml", "name: A\nage: 1\n---\nname: B\nage: 2\n");

        let mut stdout = BufferSink::new();
        let mut stderr = BufferSink::new();
        let renderer = RichDiagnosticRenderer::new();
        let mut ctx = CliContext::new(PathBuf::from("/ws"), &mut stdout, &mut stderr, &renderer);
        let evaluator = CueEvaluator::new();
        let opts = EvalOptions::default();

        // Valid JSON against closed #Person schema (also checks `"package"` key escaping)
        let schemas_err = execute_eval_request_with_fs(
            &mut ctx,
            &fs,
            &evaluator,
            &EvalRequest {
                inputs: &["schema.cue".into(), "bad.json".into()],
                eval_options: &opts,
                expressions: &[],
                schemas: &["#Person".into()],
                independent_data_docs: true,
                require_schema_for_data: true,
            },
        )
        .unwrap();
        assert!(
            !schemas_err.items[0].1.collect_errors().is_empty(),
            "negative age should fail #Person bound"
        );

        // Multi-document YAML validated against #Person
        let multi_ok = execute_eval_request_with_fs(
            &mut ctx,
            &fs,
            &evaluator,
            &EvalRequest {
                inputs: &["schema.cue".into(), "multi.yaml".into()],
                eval_options: &opts,
                expressions: &[],
                schemas: &["#Person".into()],
                independent_data_docs: true,
                require_schema_for_data: true,
            },
        )
        .unwrap();
        assert_eq!(multi_ok.items.len(), 2);
        assert_eq!(multi_ok.items[0].1.lookup_field("name").unwrap().as_str(), Some("A"));
        assert_eq!(multi_ok.items[1].1.lookup_field("name").unwrap().as_str(), Some("B"));

        // `-d` + `-e` expression inside unified schema + json
        let with_expr = execute_eval_request_with_fs(
            &mut ctx,
            &fs,
            &evaluator,
            &EvalRequest {
                inputs: &["schema.cue".into(), "multi.yaml".into()],
                eval_options: &opts,
                expressions: &["age + 10".into()],
                schemas: &["#Person".into()],
                independent_data_docs: false,
                require_schema_for_data: false,
            },
        )
        .unwrap();
        assert_eq!(with_expr.items.len(), 2);
        assert_eq!(with_expr.items[0].1.as_int().unwrap().to_string(), "11");
        assert_eq!(with_expr.items[1].1.as_int().unwrap().to_string(), "12");
    }

    #[test]
    fn batch_keeps_each_document_and_expression_source() {
        use rscue_core::SourceFile;

        let fs = MemoryFileSystem::new()
            .with_file("/ws/schema.cue", "age: int\n")
            .with_file("/ws/input.jsonl", "{\"age\":11}\n{\"age\":22}\n");
        let mut stdout = BufferSink::new();
        let mut stderr = BufferSink::new();
        let renderer = RichDiagnosticRenderer::new();
        let mut ctx = CliContext::new(PathBuf::from("/ws"), &mut stdout, &mut stderr, &renderer);
        let evaluator = CueEvaluator::new();
        let req = EvalRequest {
            inputs: &["schema.cue".into(), "input.jsonl".into()],
            eval_options: &EvalOptions::default(),
            expressions: &[],
            schemas: &[],
            independent_data_docs: true,
            require_schema_for_data: true,
        };
        let batch = execute_eval_request_with_fs(&mut ctx, &fs, &evaluator, &req).unwrap();
        let map = batch.source_map;
        for (path, age) in [("input.jsonl", "11"), ("input.jsonl#2", "22")] {
            let id = map.file_by_path(path).unwrap();
            assert!(map.get_file(id).unwrap().source().contains(age));
        }

        let expr_req = EvalRequest {
            expressions: &["age".into(), "age + 1".into()],
            schemas: &["{age: int}".into()],
            ..req
        };
        let batch = execute_eval_request_with_fs(&mut ctx, &fs, &evaluator, &expr_req).unwrap();
        let ages: Vec<_> = batch.items.iter()
            .map(|(_, value)| value.as_int().unwrap().to_string())
            .collect();
        assert_eq!(ages, ["11", "12", "22", "23"]);
        for age in ["11", "22"] {
            assert!(batch.source_map.files().iter()
                .any(|file| file.path() == "<eval-expr>" && file.source().contains(age)));
        }
    }

    #[test]
    fn standalone_json_and_yaml_data_to_cue_preserves_keywords_and_types() {
        let fs = MemoryFileSystem::new().with_file(
            "/ws/doc.json",
            r#"{"package": "main", "if": true, "count": 42, "ratio": 2.0, "arr": [1, 2]}"#,
        );
        let mut stdout = BufferSink::new();
        let mut stderr = BufferSink::new();
        let renderer = RichDiagnosticRenderer::new();
        let mut ctx = CliContext::new(PathBuf::from("/ws"), &mut stdout, &mut stderr, &renderer);
        let evaluator = CueEvaluator::new();
        let opts = EvalOptions::default();

        let batch = execute_eval_request_with_fs(
            &mut ctx,
            &fs,
            &evaluator,
            &EvalRequest {
                inputs: &["doc.json".into()],
                eval_options: &opts,
                expressions: &[],
                schemas: &[],
                independent_data_docs: false,
                require_schema_for_data: false,
            },
        )
        .unwrap();
        assert!(!has_diagnostic_errors(&batch.diagnostics));
        let root = &batch.items[0].1;
        assert_eq!(root.lookup_field("package").unwrap().as_str(), Some("main"));
        assert_eq!(root.lookup_field("if").unwrap().as_bool(), Some(true));
        assert_eq!(root.lookup_field("ratio").unwrap().kind(), rscue_core::ValueKind::Float);
    }
}
