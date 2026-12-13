//! Schema generation for the CLI and the CUE OpenAPI package.
//!
//! A materialized value alone cannot distinguish a reference from its expansion
//! or carry the comments attached to a declaration. Keep the file and the
//! selected struct span together until schemas and their references are emitted.

mod emitter;
mod json;
mod projection;
mod references;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rscue_core::{FileId, Severity, Span, Spanned, VecDiagnosticSink};
use rscue_parser::{
    AstArena, AstVisitor, Decl, DeclId, Expr, ExprId, FieldId, FieldLabelKind, visit,
};
use serde_json::{Value, json};

use emitter::{Emitter, merge};

/// Output dialect and document-level options.
#[derive(Debug)]
pub enum SchemaFormat<'a> {
    JsonSchema {
        selector: Option<&'a str>,
    },
    OpenApi {
        version: &'a str,
        info: Option<Value>,
        expand_references: bool,
        selector: Option<&'a str>,
        all_schemas: bool,
    },
}

/// One complete CUE file or a struct literal selected inside a file.
#[derive(Clone, Copy, Debug)]
pub struct SchemaSource<'a> {
    file: FileId,
    text: &'a str,
    scope: Option<Span>,
}

impl<'a> SchemaSource<'a> {
    pub fn file(file: FileId, text: &'a str) -> Self {
        Self {
            file,
            text,
            scope: None,
        }
    }

    pub fn scoped(span: Span, text: &'a str) -> Self {
        Self {
            file: span.file,
            text,
            scope: Some(span),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SchemaError(String);

fn invalid(reason: impl fmt::Display) -> SchemaError {
    SchemaError(reason.to_string())
}

/// Generate a single document, merging declarations from all package files.
pub fn generate<'a>(
    sources: impl IntoIterator<Item = SchemaSource<'a>>,
    format: SchemaFormat<'_>,
) -> Result<Value, SchemaError> {
    generate_inner(sources, format, None)
}

/// Generate a schema using the evaluated selection for computed scalars
/// and the original source for constraints and reference identity.
pub fn generate_for_value<'a>(
    sources: impl IntoIterator<Item = SchemaSource<'a>>,
    format: SchemaFormat<'_>,
    value: &dyn rscue_core::ValueView,
) -> Result<Value, SchemaError> {
    generate_inner(sources, format, Some(value))
}

fn generate_inner<'a>(
    sources: impl IntoIterator<Item = SchemaSource<'a>>,
    format: SchemaFormat<'_>,
    value: Option<&dyn rscue_core::ValueView>,
) -> Result<Value, SchemaError> {
    let openapi = matches!(format, SchemaFormat::OpenApi { .. });
    let selector = match &format {
        SchemaFormat::JsonSchema { selector } | SchemaFormat::OpenApi { selector, .. } => *selector,
    }
    .map(str::trim);
    let openapi31 = matches!(
        format,
        SchemaFormat::OpenApi {
            version: "3.1.0",
            ..
        }
    );
    let all = matches!(
        format,
        SchemaFormat::OpenApi {
            all_schemas: true,
            ..
        }
    );
    let mut files = Vec::new();
    let mut document = Document {
        shape: json!({"type":"object"}),
        ..Document::default()
    };
    for source in sources {
        let mut diagnostics = VecDiagnosticSink::new();
        let (ast, arena) = rscue_parser::parse_file(source.file, source.text, &mut diagnostics);
        if let Some(error) = diagnostics
            .diagnostics()
            .iter()
            .find(|d| d.severity == Severity::Error)
        {
            return Err(invalid(&error.message));
        }
        let decls = if let Some(span) = source.scope {
            let mut finder = FindScope {
                target: span,
                path: Vec::new(),
                found: None,
            };
            finder.visit_file(&arena, &ast);
            let (id, prefix) = finder
                .found
                .ok_or_else(|| invalid("cannot locate schema struct in source"))?;
            let Expr::Struct(st) = arena.expr(id) else {
                unreachable!()
            };
            if document.prefix.is_empty() {
                document.prefix = prefix;
            }
            arena.decl_list(st.decls)
        } else {
            if document.title.is_none() {
                document.title = file_title(source.text);
            }
            arena.decl_list(ast.decls)
        };
        let decls = decls.to_vec();
        files.push(projection::Source {
            arena,
            decls,
            text: source.text,
        });
    }
    let mut needed = None;
    let mut synthetic = None;
    if let Some(text) = selector {
        let mut diagnostics = VecDiagnosticSink::new();
        let (id, arena) = rscue_parser::parse_expr(FileId::new(0), text, &mut diagnostics);
        if let Some(err) = diagnostics
            .diagnostics()
            .iter()
            .find(|err| err.severity == Severity::Error)
        {
            return Err(invalid(&err.message));
        }
        if !all {
            needed = Some(projection::inputs(&files, &arena, id));
        }
        if let Expr::Struct(st) = arena.expr(id) {
            let emitter = Emitter {
                arena: &arena,
                text,
                openapi,
                value,
                projection: None,
                closed: false,
                openapi31,
            };
            let mut output = Document {
                shape: json!({"type":"object"}),
                ..Document::default()
            };
            output.add(&emitter, arena.decl_list(st.decls), None, None)?;
            synthetic = Some(output);
        }
    }
    for file in files {
        let emitter = Emitter {
            arena: &file.arena,
            text: file.text,
            value: value.filter(|_| selector.is_none()),
            projection: selector.zip(value),
            closed: false,
            openapi,
            openapi31,
        };
        document.add(&emitter, &file.decls, selector, needed.as_ref())?;
    }
    if let Some(output) = synthetic {
        document.selection = Some(output.definitions.keys().cloned().collect());
        document.definitions.extend(output.definitions);
        document.selected = Some(output.shape);
    }
    document.finish(format)
}

/// Track lexical field names when a schema is passed by reference. An
/// anonymous argument of a call has no path, even inside a named field.
struct FindScope {
    target: Span,
    path: Vec<String>,
    found: Option<(ExprId, String)>,
}

impl AstVisitor for FindScope {
    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        let count = self.path.len();
        for label in arena.field_labels(field.labels) {
            let name = match label.kind {
                FieldLabelKind::Ident(i) => arena.str(i.name).trim_start_matches('#'),
                FieldLabelKind::String(s) => arena.str(s.value),
                _ => continue,
            };
            self.path.push(name.to_owned());
        }
        self.visit_expr(arena, field.value);
        self.path.truncate(count);
    }

    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        let expr = arena.expr(id);
        let span = expr.span();
        if self.found.is_some() || span.start > self.target.start || span.end < self.target.end {
            return;
        }
        if span == self.target && matches!(expr, Expr::Struct(_)) {
            self.found = Some((id, self.path.join(".")));
        } else if matches!(expr, Expr::Call { .. }) {
            let outer = std::mem::take(&mut self.path);
            visit::walk_expr(self, arena, id);
            self.path = outer;
        } else {
            visit::walk_expr(self, arena, id);
        }
    }
}

fn file_title(text: &str) -> Option<String> {
    let mut lines = text.trim_start().lines().peekable();
    let mut title = Vec::new();
    while let Some(comment) = lines.peek().and_then(|s| s.strip_prefix("//")) {
        title.push(comment.trim());
        lines.next();
    }
    (!title.is_empty()
        && lines
            .peek()
            .is_some_and(|line| line.trim().is_empty() || line.starts_with("package ")))
    .then(|| title.join(" "))
}

#[derive(Default)]
struct Document {
    definitions: BTreeMap<String, Value>,
    shape: Value,
    title: Option<String>,
    version: Option<String>,
    selected: Option<Value>,
    selection: Option<BTreeSet<String>>,
    prefix: String,
}

impl Document {
    fn add(
        &mut self,
        emitter: &Emitter<'_>,
        decls: &[DeclId],
        selector: Option<&str>,
        needed: Option<&BTreeSet<String>>,
    ) -> Result<(), SchemaError> {
        let arena = emitter.arena;
        for &decl in decls {
            let fid = match arena.decl(decl) {
                Decl::Field(id) => *id,
                Decl::Let(_) | Decl::Attr(_) | Decl::Ellipsis(_) => continue,
                Decl::Embedding(embedding)
                    if let rscue_parser::EmbeddingKind::Expr(id) = embedding.kind =>
                {
                    let shape = emitter.expr(id)?;
                    if emitter.openapi {
                        if selector.is_none() && shape != json!({"type":"object"}) {
                            return Err(invalid("openapi: unsupported top-level embedding"));
                        }
                    } else if self.shape == json!({"type":"object"}) {
                        self.shape = shape;
                    } else {
                        merge(&mut self.shape, shape);
                    }
                    continue;
                }
                _ => return Err(invalid("cannot represent a computed schema declaration")),
            };
            let field = arena.field(fid);
            let labels = arena.field_labels(field.labels);
            if let FieldLabelKind::Pattern(id) = labels[0].kind {
                if !emitter.openapi && selector.is_none() {
                    let child = emitter.child(&labels[0].kind)?;
                    emitter.pattern(&mut self.shape, id, child.field_value(field)?)?;
                }
                continue;
            }
            let first = emitter.label(&labels[0].kind)?;
            let identifier = matches!(labels[0].kind, FieldLabelKind::Ident(_));
            if first == "$version" && emitter.openapi {
                let Expr::String(v) = arena.expr(field.value) else {
                    return Err(invalid("$version must be a string"));
                };
                self.version = Some(arena.str(v.value).to_owned());
                continue;
            }
            if needed.is_some_and(|names| !names.contains(&first)) {
                continue;
            }
            let private = identifier && first.starts_with(['#', '_']);
            if emitter.openapi && !private && selector.is_none() {
                if labels[0].constraint == rscue_parser::FieldConstraint::Optional {
                    continue;
                }
                return Err(invalid(format!(
                    "openapi: unsupported top-level field {first:?}"
                )));
            }
            let child = emitter.child(&labels[0].kind)?;
            let mut expr = child.field_value(field)?;
            emitter.describe(field.span, &mut expr);
            if private {
                merge(
                    self.definitions.entry(first).or_insert_with(|| json!({})),
                    expr,
                );
            } else {
                child.property(&mut self.shape, first, labels[0].constraint, expr)?;
            }
        }
        Ok(())
    }

    fn finish(mut self, format: SchemaFormat<'_>) -> Result<Value, SchemaError> {
        match format {
            SchemaFormat::OpenApi {
                version,
                info,
                expand_references,
                selector,
                all_schemas,
            } => {
                if !matches!(version, "3.0.0" | "3.1.0") {
                    return Err(invalid(format!("unsupported version {version}")));
                }
                let info = info.unwrap_or_else(|| {
                    json!({
                        "title":self.title.as_deref().unwrap_or("Generated by cue."),
                        "version":self.version.as_deref().unwrap_or("no version")
                    })
                });
                self.shape["$defs"] = Value::Object(self.definitions.into_iter().collect());
                let components =
                    references::components(&self.shape, selector, self.selection, all_schemas)?;
                let schemas = references::resolve(components, &self.prefix, expand_references)?;
                Ok(
                    json!({"openapi":version,"info":info,"paths":{},"components":{"schemas":schemas}}),
                )
            }
            SchemaFormat::JsonSchema { selector } => json::finish(
                self.shape,
                self.definitions,
                self.selected,
                selector,
                self.title.as_deref(),
            ),
        }
    }
}
