//! Translate source constraints before evaluation erases their references.
use rscue_core::{Span, Spanned};
use rscue_parser::{
    AstArena, BinaryOp, Decl, DeclId, Expr, ExprId, Field, FieldConstraint, FieldLabelKind, UnaryOp,
};
use serde_json::{Value, json};

use super::{SchemaError, invalid, references};

pub(super) fn property(
    shape: &mut Value,
    name: String,
    constraint: FieldConstraint,
    child: Value,
) -> Result<(), SchemaError> {
    let obj = shape
        .as_object_mut()
        .ok_or_else(|| invalid("expected an object schema"))?;
    if constraint != FieldConstraint::Optional {
        let required = obj
            .entry("required")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| invalid("invalid required list"))?;
        if !required.iter().any(|v| v == &name) {
            required.push(json!(name));
        }
    }
    let props = obj
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid("invalid properties"))?;
    merge(props.entry(name).or_insert_with(|| json!({})), child);
    Ok(())
}

pub(super) fn merge(shape: &mut Value, other: Value) {
    if shape == &other {
        return;
    }
    if let (Some(a), Value::Object(b)) = (shape.as_object_mut(), &other)
        && b.iter()
            .all(|(key, value)| a.get(key).is_none_or(|old| old == value))
    {
        a.extend(b.clone());
        return;
    }
    *shape = json!({"allOf":[shape.take(),other]});
}

pub(super) struct Emitter<'a> {
    pub arena: &'a AstArena,
    pub text: &'a str,
    pub openapi: bool,
    pub openapi31: bool,
}

impl Emitter<'_> {
    pub fn label(&self, kind: &FieldLabelKind) -> Result<String, SchemaError> {
        match kind {
            FieldLabelKind::Ident(n) => Ok(self.arena.str(n.name).to_owned()),
            FieldLabelKind::String(n) => Ok(self.arena.str(n.value).to_owned()),
            _ => Err(invalid("cannot represent a dynamic label in this schema")),
        }
    }

    pub fn describe(&self, span: Span, expr: &mut Value) {
        let before = &self.text[..span.start as usize];
        let Some((previous, indent)) = before.rsplit_once('\n') else {
            return;
        };
        if !indent.trim().is_empty() {
            return;
        }
        let mut lines = previous
            .split('\n')
            .rev()
            .map_while(|line| line.trim().strip_prefix("//").map(str::trim))
            .collect::<Vec<_>>();
        if lines.is_empty() {
            return;
        }
        lines.reverse();
        let mut annotated = json!({"description":lines.join("\n")});
        merge(&mut annotated, expr.take());
        *expr = annotated;
    }

    pub fn field_value(&self, field: &Field) -> Result<Value, SchemaError> {
        let mut child = self.expr(field.value)?;
        for label in self.arena.field_labels(field.labels)[1..].iter().rev() {
            let mut wrapper = json!({"type":"object"});
            if matches!(label.kind, FieldLabelKind::Pattern(_)) {
                wrapper["additionalProperties"] = child;
            } else {
                property(
                    &mut wrapper,
                    self.label(&label.kind)?,
                    label.constraint,
                    child,
                )?;
            }
            child = wrapper;
        }
        Ok(child)
    }

    fn object(&self, decls: &[DeclId]) -> Result<Value, SchemaError> {
        let mut result = json!({"type":"object"});
        for &id in decls {
            match self.arena.decl(id) {
                Decl::Field(fid) => {
                    let field = self.arena.field(*fid);
                    let first = &self.arena.field_labels(field.labels)[0];
                    if matches!(first.kind, FieldLabelKind::Pattern(_)) {
                        result["additionalProperties"] = self.field_value(field)?;
                        continue;
                    }
                    let name = self.label(&first.kind)?;
                    if matches!(first.kind, FieldLabelKind::Ident(_))
                        && name.starts_with(['_', '#'])
                    {
                        continue;
                    }
                    let mut child = self.field_value(field)?;
                    self.describe(field.span, &mut child);
                    property(&mut result, name, first.constraint, child)?;
                }
                Decl::Ellipsis(_) | Decl::Attr(_) | Decl::Let(_) => {}
                _ => return Err(invalid("cannot represent a computed schema declaration")),
            }
        }
        Ok(result)
    }

    fn literal(&self, value: Value) -> Value {
        if !self.openapi {
            return json!({"const":value});
        }
        let kind = match &value {
            Value::String(_) => "string",
            Value::Number(num) if num.is_i64() || num.is_u64() => "integer",
            Value::Number(_) => "number",
            Value::Bool(_) => "boolean",
            Value::Null => return json!({"enum":[null],"nullable":true}),
            _ => return json!({"enum":[value]}),
        };
        json!({"type":kind,"enum":[value]})
    }

    fn union(&self, id: ExprId) -> Result<Value, SchemaError> {
        let mut pending = vec![id];
        let mut options = Vec::new();
        let mut literals = Vec::new();
        let mut default = None;
        let mut nullable = false;
        while let Some(arm) = pending.pop() {
            match self.arena.expr(arm) {
                Expr::Binary {
                    op: BinaryOp::Or,
                    lhs,
                    rhs,
                    ..
                } => {
                    pending.extend([*rhs, *lhs]);
                    continue;
                }
                Expr::Paren { inner, .. } => {
                    pending.push(*inner);
                    continue;
                }
                Expr::Null(_) if self.openapi => {
                    nullable = true;
                    continue;
                }
                _ => {}
            }
            let schema = self.expr(arm)?;
            let value = if self.openapi {
                schema
                    .get("enum")
                    .and_then(Value::as_array)
                    .and_then(|vals| vals.first())
            } else {
                schema.get("const")
            };
            if matches!(
                self.arena.expr(arm),
                Expr::Unary {
                    op: UnaryOp::Default,
                    ..
                }
            ) {
                default = value.cloned();
            }
            if self.openapi
                && let Some(value) = value
            {
                if !literals.contains(value) {
                    literals.push(value.clone());
                }
                continue;
            }
            options.push(schema);
        }
        // Group literal disjuncts into an enum. Only a default covered
        // by a broader alternative may be dropped from that enum.
        if self.openapi
            && let Some(default) = &default
        {
            if default.is_null() {
                nullable = true;
            }
            if default.is_null()
                || options
                    .iter()
                    .any(|schema| accepts_literal(schema, default))
            {
                literals.retain(|v| v != default);
            }
        }
        let literal_type = literals
            .first()
            .and_then(|v| self.literal(v.clone()).get("type").cloned());
        let homogeneous = literals
            .iter()
            .all(|v| self.literal(v.clone()).get("type") == literal_type.as_ref());
        let mut result = if options.is_empty() {
            let mut enum_schema = if homogeneous && let Some(ty) = literal_type {
                json!({"type":ty})
            } else {
                json!({})
            };
            if literals.is_empty() {
                enum_schema["enum"] = json!([null]);
            } else {
                enum_schema["enum"] = Value::Array(literals);
            }
            enum_schema
        } else if options.len() == 1 && literals.is_empty() {
            options.pop().unwrap()
        } else if self.openapi {
            let ty = options[0].get("type").cloned();
            let common = ty.is_some()
                && options.iter().all(|v| v.get("type") == ty.as_ref())
                && (literals.is_empty() || (homogeneous && literal_type == ty));
            let mut outer = json!({});
            if common {
                outer["type"] = ty.unwrap();
                for option in &mut options {
                    option.as_object_mut().unwrap().shift_remove("type");
                }
            }
            if !literals.is_empty() {
                options.insert(0, json!({"enum":literals}));
            }
            if let Some(value) = default.take() {
                outer["default"] = value;
            }
            outer["oneOf"] = Value::Array(options);
            outer
        } else {
            json!({"anyOf":options})
        };
        if nullable {
            result["nullable"] = json!(true);
        }
        if let Some(value) = default {
            result["default"] = value;
        }
        Ok(result)
    }

    pub fn expr(&self, id: ExprId) -> Result<Value, SchemaError> {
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
                    "bytes" if self.openapi => {
                        return Ok(json!({"type":"string","format":"binary"}));
                    }
                    "bytes" => return Ok(json!({"type":"string","contentEncoding":"base64"})),
                    "int32" | "int64" if self.openapi => {
                        return Ok(json!({"type":"integer","format":name}));
                    }
                    "int8" | "int16" | "uint8" | "uint16" | "uint32" | "uint64" => {
                        let (min, max) = match name {
                            "int8" => (i8::MIN as i64, i8::MAX as u64),
                            "int16" => (i16::MIN as i64, i16::MAX as u64),
                            "uint8" => (0, u8::MAX as u64),
                            "uint16" => (0, u16::MAX as u64),
                            "uint32" => (0, u32::MAX as u64),
                            _ => (0, u64::MAX),
                        };
                        return Ok(json!({"type":"integer","minimum":min,"maximum":max}));
                    }
                    "float32" if self.openapi => {
                        return Ok(json!({"type":"number","format":"float"}));
                    }
                    "float64" if self.openapi => {
                        return Ok(json!({"type":"number","format":"double"}));
                    }
                    "int" | "int32" | "int64" => "integer",
                    "uint" => {
                        return Ok(json!({"type":"integer","minimum":0}));
                    }
                    "float" | "float32" | "float64" | "number" => "number",
                    _ if name.starts_with('#') => {
                        let path = if self.openapi {
                            references::ROOT
                        } else {
                            "#/$defs/"
                        };
                        return Ok(json!({"$ref":format!("{path}{}",&name[1..])}));
                    }
                    _ => {
                        return Err(invalid(format!(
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
                if self.openapi {
                    if let Some(ell) = list.ellipsis {
                        if !prefix.is_empty() {
                            return Err(invalid(
                                "cannot represent fixed and variable list elements together in OpenAPI",
                            ));
                        }
                        schema["items"] = match ell.ty {
                            Some(ty) => self.expr(ty)?,
                            None => json!({}),
                        };
                    } else if !prefix.is_empty() {
                        schema["items"] = Value::Array(prefix);
                    }
                    return Ok(schema);
                }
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
                let mut right = self.expr(*rhs)?;
                if self.openapi {
                    match (
                        result.get("type").and_then(Value::as_str),
                        right.get("type").and_then(Value::as_str),
                    ) {
                        (Some("number"), Some("integer")) => result["type"] = json!("integer"),
                        (Some("integer"), Some("number")) => right["type"] = json!("integer"),
                        _ => {}
                    }
                }
                merge(&mut result, right);
                Ok(result)
            }
            Expr::Binary {
                op: BinaryOp::Or, ..
            } => self.union(id),
            Expr::Unary {
                op: UnaryOp::Default,
                expr,
                ..
            } => self.expr(*expr),
            Expr::Unary { op, expr, .. } => {
                let v: Value = serde_json::from_str(raw(*expr)).map_err(invalid)?;
                Ok(match op {
                    UnaryOp::Ge if self.openapi => json!({"type":"number","minimum":v}),
                    UnaryOp::Le if self.openapi => json!({"type":"number","maximum":v}),
                    UnaryOp::Ge => json!({"minimum":v}),
                    UnaryOp::Le => json!({"maximum":v}),
                    UnaryOp::Gt if self.openapi && !self.openapi31 => {
                        json!({"type":"number","minimum":v,"exclusiveMinimum":true})
                    }
                    UnaryOp::Lt if self.openapi && !self.openapi31 => {
                        json!({"type":"number","maximum":v,"exclusiveMaximum":true})
                    }
                    UnaryOp::Gt => json!({"exclusiveMinimum":v}),
                    UnaryOp::Lt => json!({"exclusiveMaximum":v}),
                    UnaryOp::Match => json!({"type":"string","pattern":v}),
                    UnaryOp::NotMatch => json!({"type":"string","not":{"pattern":v}}),
                    UnaryOp::Eq => self.literal(v),
                    UnaryOp::Ne => json!({"not":self.literal(v)}),
                    UnaryOp::Neg => {
                        self.literal(serde_json::from_str::<Value>(raw(id)).map_err(invalid)?)
                    }
                    _ => return Err(invalid(format!("unsupported schema bound {}", raw(id)))),
                })
            }
            Expr::String(s) => Ok(self.literal(json!(self.arena.str(s.value)))),
            Expr::Int(_) | Expr::Float(_) | Expr::Bool { .. } | Expr::Null(_) => {
                Ok(self.literal(serde_json::from_str::<Value>(raw(id)).map_err(invalid)?))
            }
            Expr::Call { func, args, .. } => {
                let name = raw(*func);
                let ids = self.arena.expr_list(*args);
                match (name, ids) {
                    ("close" | "__closeAll", [arg]) => {
                        let mut obj = self.expr(*arg)?;
                        if !self.openapi {
                            obj["additionalProperties"] = Value::Bool(false);
                        }
                        Ok(obj)
                    }
                    ("matchIf", [condition, yes, no]) => Ok(
                        json!({"if":self.expr(*condition)?,"then":self.expr(*yes)?,"else":self.expr(*no)?}),
                    ),
                    ("matchN", [n, list]) if raw(*n) == "1" => {
                        let Expr::List(items) = self.arena.expr(*list) else {
                            return Err(invalid("expected a list of matchN schemas"));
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
                        shape[key] = serde_json::from_str(raw(*n)).map_err(invalid)?;
                        Ok(shape)
                    }
                    _ => Err(invalid(format!("unsupported schema function {name}"))),
                }
            }
            _ => Err(invalid(format!("cannot express {} as a schema", raw(id)))),
        }
    }
}

fn accepts_literal(schema: &Value, value: &Value) -> bool {
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => value.is_boolean(),
        Some("string") => value.is_string() && schema.get("pattern").is_none(),
        Some("integer" | "number") => {
            let Some(number) = value.as_f64() else {
                return false;
            };
            if schema["type"] == "integer" && number.fract() != 0.0 {
                return false;
            }
            let min = schema["minimum"].as_f64().unwrap_or(f64::NEG_INFINITY);
            let max = schema["maximum"].as_f64().unwrap_or(f64::INFINITY);
            (number > min || (number == min && schema["exclusiveMinimum"] != true))
                && (number < max || (number == max && schema["exclusiveMaximum"] != true))
        }
        _ => false,
    }
}
