//! Schema generation for the CLI and the CUE OpenAPI package.
//!
//! A materialized value alone cannot distinguish a reference from its expansion
//! or carry the comments attached to a declaration. Keep the file and the
//! selected struct span together until schemas and their references are emitted.

mod emitter;
mod references;

use std::collections::BTreeMap;
use std::fmt;

use rscue_core::{FileId, Severity, Span, Spanned, VecDiagnosticSink};
use rscue_parser::{
    AstArena, AstVisitor, Decl, DeclId, Expr, ExprId, FieldId, FieldLabelKind, visit,
};
use serde_json::{Value, json};

use emitter::{Emitter, merge, property};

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
    let openapi = matches!(format, SchemaFormat::OpenApi { .. });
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
        let emitter = Emitter {
            arena: &arena,
            text: source.text,
            openapi,
            openapi31: matches!(
                format,
                SchemaFormat::OpenApi {
                    version: "3.1.0",
                    ..
                }
            ),
        };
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
        document.add(&emitter, decls, &format)?;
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
    prefix: String,
}

impl Document {
    fn add(
        &mut self,
        emitter: &Emitter<'_>,
        decls: &[DeclId],
        format: &SchemaFormat<'_>,
    ) -> Result<(), SchemaError> {
        let arena = emitter.arena;
        for &decl in decls {
            let fid = match arena.decl(decl) {
                Decl::Field(id) => *id,
                Decl::Let(_) | Decl::Attr(_) | Decl::Ellipsis(_) => continue,
                _ => return Err(invalid("cannot represent a computed schema declaration")),
            };
            let field = arena.field(fid);
            let labels = arena.field_labels(field.labels);
            let first = emitter.label(&labels[0].kind)?;
            let identifier = matches!(labels[0].kind, FieldLabelKind::Ident(_));
            if identifier && first.starts_with('_') {
                continue;
            }
            if first == "$version" && emitter.openapi {
                let Expr::String(v) = arena.expr(field.value) else {
                    return Err(invalid("$version must be a string"));
                };
                self.version = Some(arena.str(v.value).to_owned());
                continue;
            }
            let definition = identifier.then(|| first.strip_prefix('#')).flatten();
            if emitter.openapi && definition.is_none() {
                return Err(invalid(format!(
                    "openapi: unsupported top-level field {first:?}"
                )));
            }
            let mut expr = emitter.field_value(field)?;
            emitter.describe(field.span, &mut expr);
            if matches!(format, SchemaFormat::JsonSchema {selector:Some(path)} if path == &first) {
                merge(self.selected.get_or_insert_with(|| json!({})), expr.clone());
            }
            if let Some(name) = definition {
                merge(
                    self.definitions
                        .entry(name.to_owned())
                        .or_insert_with(|| json!({})),
                    expr,
                );
            } else {
                property(&mut self.shape, first, labels[0].constraint, expr)?;
            }
        }
        Ok(())
    }

    fn finish(self, format: SchemaFormat<'_>) -> Result<Value, SchemaError> {
        match format {
            SchemaFormat::OpenApi {
                version,
                info,
                expand_references,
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
                let schemas =
                    references::resolve(self.definitions, &self.prefix, expand_references)?;
                Ok(
                    json!({"openapi":version,"info":info,"paths":{},"components":{"schemas":schemas}}),
                )
            }
            SchemaFormat::JsonSchema { selector } => {
                let mut value = json!({"$schema":"https://json-schema.org/draft/2020-12/schema"});
                let shape = match selector {
                    Some(path) => self
                        .selected
                        .ok_or_else(|| invalid(format!("cannot find schema {path:?}")))?,
                    None => self.shape,
                };
                merge(&mut value, shape);
                if !self.definitions.is_empty() {
                    value["$defs"] = json!(self.definitions);
                }
                Ok(value)
            }
        }
    }
}
