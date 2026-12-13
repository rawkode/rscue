//! Emit JSON Schema or OpenAPI from source constraints. A frozen value by
//! itself cannot distinguish a reference from its expansion, or a required
//! field from a field which just happens to have a concrete default.
use rscue_core::{Spanned, VecDiagnosticSink};
use rscue_parser::{
    AstArena, BinaryOp, Decl, DeclId, Expr, ExprId, FieldConstraint, FieldLabelKind, UnaryOp,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

use super::super::sources::Sources;
use super::{CliError, data_body, format, plain};

pub(in crate::commands) fn encode(
    sources: &Sources,
    root: usize,
    selector: Option<&str>,
    encoding: &str,
) -> Result<String, CliError> {
    let openapi = encoding.starts_with("openapi");
    let mut definitions = BTreeMap::new();
    let mut shape = json!({"type":"object"});
    let mut title = String::new();
    let mut version = "0.0.0".to_owned();
    let mut selected = None;
    for file in &sources.graph.packages[root].files {
        let text = sources.text(file.file_id);
        let (ast, arena) =
            rscue_parser::parse_file(file.file_id, text, &mut VecDiagnosticSink::new());
        if title.is_empty() {
            title = text
                .trim_start()
                .lines()
                .take_while(|l| l.starts_with("//"))
                .map(|l| l.trim_start_matches('/').trim())
                .collect::<Vec<_>>()
                .join(" ");
        }
        let emitter = Emitter {
            arena: &arena,
            text,
            openapi,
        };
        let decls = arena.decl_list(ast.decls);
        for &decl in decls {
            let Decl::Field(fid) = arena.decl(decl) else {
                continue;
            };
            let f = arena.field(*fid);
            let labels = arena.field_labels(f.labels);
            let first = emitter.label(&labels[0].kind)?;
            let mut expr = emitter.expr(f.value)?;
            for label in labels[1..].iter().rev() {
                let mut obj = json!({"type":"object"});
                property(
                    &mut obj,
                    emitter.label(&label.kind)?,
                    label.constraint,
                    expr,
                )?;
                expr = obj;
            }
            if Some(&*first) == selector {
                selected = Some(expr.clone());
            }
            if let Some(name) = first.strip_prefix('#') {
                merge(
                    definitions
                        .entry(name.to_owned())
                        .or_insert_with(|| json!({})),
                    expr,
                );
            } else if first == "$version" && openapi {
                if let Expr::String(v) = arena.expr(f.value) {
                    version = arena.str(v.value).to_owned();
                }
            } else if !first.starts_with('_') {
                property(&mut shape, first, labels[0].constraint, expr)?;
            }
        }
    }
    let result = if openapi {
        json!({"openapi":"3.0.0","info":{"title":title,"version":version},"paths":{},"components":{"schemas":definitions}})
    } else {
        let mut value = json!({"$schema":"https://json-schema.org/draft/2020-12/schema"});
        if let Some(path) = selector {
            merge(
                &mut value,
                selected.ok_or_else(|| plain(format!("cannot find schema {path:?}")))?,
            );
        } else {
            merge(&mut value, shape);
        }
        if !definitions.is_empty() {
            value["$defs"] = json!(definitions);
        }
        value
    };
    match encoding.split_once('+').map_or("json", |(_, ext)| ext) {
        "cue" => format(&data_body(&result)),
        "json" => {
            let mut bytes = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
            result
                .serialize(&mut serde_json::Serializer::with_formatter(
                    &mut bytes, formatter,
                ))
                .map_err(plain)?;
            bytes.push(b'\n');
            String::from_utf8(bytes).map_err(plain)
        }
        "yaml" | "yml" => {
            let data = rscue_stdlib::json_fmt::unmarshal_json(result.to_string().as_bytes())
                .map_err(plain)?;
            Ok(rscue_export::export_yaml(&data)?)
        }
        ext => Err(plain(format!("unknown schema encoding {ext:?}"))),
    }
}

fn property(
    shape: &mut Value,
    name: String,
    constraint: FieldConstraint,
    child: Value,
) -> Result<(), CliError> {
    let obj = shape
        .as_object_mut()
        .ok_or_else(|| plain("expected an object schema"))?;
    if constraint != FieldConstraint::Optional {
        let required = obj
            .entry("required")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| plain("invalid required list"))?;
        if !required.iter().any(|v| v == &name) {
            required.push(json!(name));
        }
    }
    let props = obj
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| plain("invalid properties"))?;
    merge(props.entry(name).or_insert_with(|| json!({})), child);
    Ok(())
}

fn merge(shape: &mut Value, other: Value) {
    if shape == &other {
        return;
    }
    if let (Some(a), Value::Object(b)) = (shape.as_object_mut(), &other) {
        if b.iter()
            .all(|(key, value)| a.get(key).is_none_or(|old| old == value))
        {
            a.extend(b.clone());
            return;
        }
    }
    *shape = json!({"allOf":[shape.take(),other]});
}

struct Emitter<'a> {
    arena: &'a AstArena,
    text: &'a str,
    openapi: bool,
}

impl Emitter<'_> {
    fn label(&self, kind: &FieldLabelKind) -> Result<String, CliError> {
        match kind {
            FieldLabelKind::Ident(n) => Ok(self.arena.str(n.name).to_owned()),
            FieldLabelKind::String(n) => Ok(self.arena.str(n.value).to_owned()),
            _ => Err(plain("cannot represent a dynamic label in this schema")),
        }
    }

    fn object(&self, decls: &[DeclId]) -> Result<Value, CliError> {
        let mut result = json!({"type":"object"});
        for &id in decls {
            match self.arena.decl(id) {
                Decl::Field(fid) => {
                    let field = self.arena.field(*fid);
                    let mut child = self.expr(field.value)?;
                    for (index, label) in self
                        .arena
                        .field_labels(field.labels)
                        .iter()
                        .enumerate()
                        .rev()
                    {
                        let mut wrapper = json!({"type":"object"});
                        match label.kind {
                            FieldLabelKind::Pattern(_) => wrapper["additionalProperties"] = child,
                            _ => {
                                let key = self.label(&label.kind)?;
                                if key.starts_with(['_', '#']) {
                                    break;
                                }
                                if index == 0 {
                                    property(&mut result, key, label.constraint, child)?;
                                    break;
                                }
                                property(&mut wrapper, key, label.constraint, child)?;
                            }
                        }
                        child = wrapper;
                        if index == 0 {
                            result["additionalProperties"] = child["additionalProperties"].take();
                        }
                    }
                }
                Decl::Ellipsis(_) | Decl::Attr(_) | Decl::Let(_) => {}
                _ => return Err(plain("cannot represent a computed schema declaration")),
            }
        }
        Ok(result)
    }

    fn expr(&self, id: ExprId) -> Result<Value, CliError> {
        let expr = self.arena.expr(id);
        let raw = |id| {
            let span = self.arena.expr(id).span();
            &self.text[span.start as usize..span.end as usize]
        };
        match expr {
            Expr::Ident(n) => {
                let name = self.arena.str(n.name);
                let ty = match name {
                    "_" => return Ok(json!({})),
                    "bool" => "boolean",
                    "string" => "string",
                    "bytes" => return Ok(json!({"type":"string","contentEncoding":"base64"})),
                    "int" | "int8" | "int16" | "int32" | "int64" => "integer",
                    "uint" | "uint8" | "uint16" | "uint32" | "uint64" => {
                        return Ok(json!({"type":"integer","minimum":0}));
                    }
                    "float" | "float32" | "float64" | "number" => "number",
                    _ if name.starts_with('#') => {
                        let path = if self.openapi {
                            "#/components/schemas/"
                        } else {
                            "#/$defs/"
                        };
                        return Ok(json!({"$ref":format!("{path}{}",&name[1..])}));
                    }
                    _ => {
                        return Err(plain(format!(
                            "cannot express reference {name:?} as a schema"
                        )));
                    }
                };
                Ok(json!({"type":ty}))
            }
            Expr::Struct(st) => self.object(self.arena.decl_list(st.decls)),
            Expr::List(list) => {
                let mut schema = json!({"type":"array"});
                let prefix = self
                    .arena
                    .expr_list(list.elems)
                    .iter()
                    .map(|id| self.expr(*id))
                    .collect::<Result<Vec<_>, _>>()?;
                if !prefix.is_empty() {
                    schema["minItems"] = json!(prefix.len());
                    schema["prefixItems"] = Value::Array(prefix);
                }
                match list.ellipsis {
                    Some(ell) => {
                        if let Some(ty) = ell.ty {
                            schema["items"] = self.expr(ty)?;
                        }
                    }
                    None if !list.open_by_default => schema["items"] = json!(false),
                    _ => {}
                }
                Ok(schema)
            }
            Expr::Paren { inner, .. } => self.expr(*inner),
            Expr::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
                ..
            } => {
                let mut result = self.expr(*lhs)?;
                merge(&mut result, self.expr(*rhs)?);
                Ok(result)
            }
            Expr::Binary {
                op: BinaryOp::Or,
                lhs,
                rhs,
                ..
            } => {
                let mut result = json!({"anyOf":[self.expr(*lhs)?,self.expr(*rhs)?]});
                for arm in [*lhs, *rhs] {
                    if let Expr::Unary {
                        op: UnaryOp::Default,
                        expr,
                        ..
                    } = self.arena.expr(arm)
                        && let Ok(default) = serde_json::from_str::<Value>(raw(*expr))
                    {
                        result["default"] = default;
                    }
                }
                Ok(result)
            }
            Expr::Unary {
                op: UnaryOp::Default,
                expr,
                ..
            } => self.expr(*expr),
            Expr::Unary { op, expr, .. } => {
                let v: Value = serde_json::from_str(raw(*expr)).map_err(plain)?;
                Ok(match op {
                    UnaryOp::Ge => json!({"minimum":v}),
                    UnaryOp::Le => json!({"maximum":v}),
                    UnaryOp::Gt if self.openapi => json!({"minimum":v,"exclusiveMinimum":true}),
                    UnaryOp::Lt if self.openapi => json!({"maximum":v,"exclusiveMaximum":true}),
                    UnaryOp::Gt => json!({"exclusiveMinimum":v}),
                    UnaryOp::Lt => json!({"exclusiveMaximum":v}),
                    UnaryOp::Match => json!({"type":"string","pattern":v}),
                    UnaryOp::NotMatch => json!({"type":"string","not":{"pattern":v}}),
                    UnaryOp::Eq => json!({"const":v}),
                    UnaryOp::Ne => json!({"not":{"const":v}}),
                    UnaryOp::Neg => {
                        json!({"const":serde_json::from_str::<Value>(raw(id)).map_err(plain)?})
                    }
                    _ => return Err(plain(format!("unsupported schema bound {}", raw(id)))),
                })
            }
            Expr::String(s) => Ok(json!({"const":self.arena.str(s.value)})),
            Expr::Int(_) | Expr::Float(_) | Expr::Bool { .. } | Expr::Null(_) => {
                Ok(json!({"const":serde_json::from_str::<Value>(raw(id)).map_err(plain)?}))
            }
            Expr::Call { func, args, .. } => {
                let name = raw(*func);
                let ids = self.arena.expr_list(*args);
                match (name, ids) {
                    ("close" | "__closeAll", [arg]) => {
                        let mut obj = self.expr(*arg)?;
                        obj["additionalProperties"] = Value::Bool(false);
                        Ok(obj)
                    }
                    ("matchIf", [condition, yes, no]) => Ok(
                        json!({"if":self.expr(*condition)?,"then":self.expr(*yes)?,"else":self.expr(*no)?}),
                    ),
                    ("matchN", [n, list]) if raw(*n) == "1" => {
                        let Expr::List(items) = self.arena.expr(*list) else {
                            return Err(plain("expected a list of matchN schemas"));
                        };
                        let choices = self
                            .arena
                            .expr_list(items.elems)
                            .iter()
                            .map(|v| self.expr(*v))
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok(json!({"oneOf":choices}))
                    }
                    (
                        "strings.MinRunes" | "strings.MaxRunes" | "list.MinItems" | "list.MaxItems",
                        [n],
                    ) => {
                        let (ty, key) = match name {
                            "strings.MinRunes" => ("string", "minLength"),
                            "strings.MaxRunes" => ("string", "maxLength"),
                            "list.MinItems" => ("array", "minItems"),
                            _ => ("array", "maxItems"),
                        };
                        let mut shape = json!({"type":ty});
                        shape[key] = serde_json::from_str(raw(*n)).map_err(plain)?;
                        Ok(shape)
                    }
                    _ => Err(plain(format!("unsupported schema function {name}"))),
                }
            }
            _ => Err(plain(format!("cannot express {} as a schema", raw(id)))),
        }
    }
}
