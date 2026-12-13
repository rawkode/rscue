//! Kubernetes' structural OpenAPI dialect and the fields supplied by the API server.
use super::{BTreeSet, CliError, Context, Mode, Value, literal, plain, quoted};
use rscue_parser::format::{Options, format_source};

pub(in crate::commands) fn crd(
    group: &str,
    version: &str,
    kind: &str,
    namespaced: bool,
    root: &Value,
    language: &str,
) -> Result<String, CliError> {
    if !root.is_object() || root.get("type").is_some_and(|value| value != "object") {
        return Err(plain("CRD root schema must describe an object"));
    }
    check_schema(root)?;
    let mut ctx = Context {
        imports: BTreeSet::new(),
        explicit: true,
        mode: Mode::Kubernetes {
            unary_eq: rscue_loader::semver::compare(language, "v0.15.0").is_ge(),
        },
    };
    let namespace = if namespaced { "!" } else { "?" };
    let api_version = quoted(&format!("{group}/{version}"));
    let resource = format!(
        r#"_embeddedResource: {{
apiVersion!: string
kind!: string
metadata?: {{...}}
}}
apiVersion: {api_version}
kind: {}
metadata!: {{
name!: string
namespace{namespace}: string
labels?: [string]: string
annotations?: [string]: string
...
}}"#,
        quoted(kind)
    );
    let expr = ctx.expression_at(root, super::Position::Resource(&resource))?;
    let mut text = format!("package {version}\n\n");
    match ctx.imports.len() {
        0 => {}
        1 => text.push_str(&format!("import \"{}\"\n\n", ctx.imports.first().unwrap())),
        _ => {
            text.push_str("import (\n");
            for name in ctx.imports {
                text.push_str(&format!("\"{name}\"\n"));
            }
            text.push_str(")\n\n");
        }
    }
    text.push_str(&format!("#{kind}: {expr}\n"));
    format_source(
        &text,
        Options {
            simplify: true,
            ..Options::default()
        },
    )
    .map_err(|err| {
        plain(format!(
            "cannot format generated #{kind}: {}",
            err[0].message
        ))
    })
}

pub(super) const DISALLOWED: &str = r#"error("disallowed")"#;

/// A CRD accepts a narrower schema dialect than standalone OpenAPI.
/// Visit only schema positions. Object values in defaults and examples
/// are data and may contain any field names.
fn check_schema(root: &Value) -> Result<(), CliError> {
    let mut queue = vec![root];
    while let Some(schema) = queue.pop() {
        let Some(obj) = schema.as_object() else {
            return Err(plain(if schema.is_boolean() {
                "boolean schemas not supported in Kubernetes CRD"
            } else {
                "expected a schema object in Kubernetes CRD"
            }));
        };
        if obj.contains_key("properties") && obj.contains_key("additionalProperties") {
            return Err(plain(
                "additionalProperties may not be combined with properties in Kubernetes CRD",
            ));
        }
        if schema["type"] == "array"
            && !schema["items"].is_object()
            && !schema["items"].is_boolean()
        {
            return Err(plain(
                r#""items" must be present when the "type" is "array" in Kubernetes CRD"#,
            ));
        }
        for (key, v) in obj {
            let require = |valid: bool, expected: &str| {
                if valid {
                    Ok(())
                } else {
                    Err(plain(format!(
                        "value of {key:?} must be {expected} in Kubernetes CRD"
                    )))
                }
            };
            match key.as_str() {
                "properties" => {
                    let fields = v
                        .as_object()
                        .ok_or_else(|| plain(r#""properties" must be an object"#))?;
                    queue.extend(fields.values());
                }
                "additionalProperties" => match v {
                    Value::Object(_) => queue.push(v),
                    Value::Bool(true) => (),
                    Value::Bool(false) => {
                        return Err(plain(
                            "additionalProperties may not be set to false in a CRD schema",
                        ));
                    }
                    _ => {
                        return Err(plain(
                            r#"value of "additionalProperties" must be an object or boolean"#,
                        ));
                    }
                },
                "items" if !v.is_boolean() && !v.is_object() => (),
                "items" | "not" => queue.push(v),
                "allOf" | "oneOf" | "anyOf" => {
                    let items = v
                        .as_array()
                        .filter(|arr| !arr.is_empty())
                        .ok_or_else(|| plain(format!("{key} requires at least one subschema")))?;
                    queue.extend(items);
                }
                "enum" => require(v.is_array(), "an array")?,
                "required" => require(
                    v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    "an array of strings",
                )?,
                "x-kubernetes-preserve-unknown-fields" => require(v == true, "true when present")?,
                "uniqueItems" if v == true => {
                    return Err(plain(
                        "cannot set uniqueItems to true in a Kubernetes schema",
                    ));
                }
                "nullable" | "uniqueItems" => require(v.is_boolean(), "a boolean")?,
                "type" | "title" | "description" | "format" | "pattern" => {
                    require(v.is_string(), "a string")?
                }
                "minLength" | "maxLength" | "minProperties" | "maxProperties" | "minItems"
                | "maxItems" => require(v.is_u64(), "a nonnegative integer")?,
                "default" | "example" | "externalDocs" | "minimum" | "maximum" | "multipleOf"
                | "exclusiveMaximum" | "exclusiveMinimum" => (),
                _ if key.starts_with("x-") => (),
                _ => {
                    return Err(plain(format!(
                        "keyword {key:?} is not supported in Kubernetes CRD"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Keep the type around a numeric enumeration. In CUE a bare integer
/// literal also constrains the numeric kind, unlike equality to its value.
pub(super) fn enumeration(values: &[Value], ty: Option<&str>, unary_eq: bool) -> Option<String> {
    let mut variants = Vec::new();
    for v in values {
        match (ty, v) {
            (Some("string"), Value::String(_))
            | (Some("boolean"), Value::Bool(_))
            | (Some("null"), Value::Null) => variants.push(literal(v, false)),
            (Some("integer" | "number"), Value::Number(n)) => {
                // Unary equality is unavailable before language version v0.15.
                variants.push(if unary_eq {
                    format!("=={n}")
                } else {
                    format!(">={n} & <={n}")
                });
            }
            (None, _) | (Some("array"), Value::Array(_)) | (Some("object"), Value::Object(_)) => {
                variants.push(literal(v, false));
            }
            _ => {}
        }
    }
    (!variants.is_empty()).then(|| variants.join(" | "))
}

fn format_constraint(schema: &Value, imports: &mut BTreeSet<&'static str>) -> Option<&'static str> {
    let (package, expr) = match schema["format"].as_str()? {
        "date-time" | "datetime" => ("time", "time.Time"),
        "date" => ("time", r#"time.Format("2006-01-02")"#),
        "uri" => ("net", "net.AbsURL"),
        _ => return None,
    };
    imports.insert(package);
    Some(expr)
}

/// Follow the order of schema keywords within each extraction pass. For
/// example, numeric bounds come after type and format, and list bounds
/// precede the list itself.
pub(super) fn constraints(
    schema: &Value,
    ty: Option<&str>,
    imports: &mut BTreeSet<&'static str>,
    terms: &mut Vec<String>,
) -> Result<(), CliError> {
    let Some(ty) = ty else { return Ok(()) };
    let mut bounds = Vec::new();
    let start = terms.len();
    for (key, v) in schema.as_object().expect("validated schema") {
        match (ty, key.as_str()) {
            ("integer", "type") => terms.push("int".into()),
            ("number" | "integer", "format") => {
                let constraint = match v.as_str() {
                    Some(fmt @ ("int32" | "int64" | "uint32" | "uint64")) => fmt,
                    Some("float") => "float32",
                    Some("double") => "float64",
                    _ => continue,
                };
                terms.push(constraint.into());
            }
            ("integer" | "number", "multipleOf") => {
                if !v.as_f64().is_some_and(|n| n > 0.) {
                    return Err(plain("multipleOf must be a positive number"));
                }
                imports.insert("math");
                terms.push(format!("math.MultipleOf({v})"));
            }
            ("number" | "integer", "minimum" | "maximum") if v.is_number() => {
                let (sign, exclusive) = if key == "minimum" {
                    (">", "exclusiveMinimum")
                } else {
                    ("<", "exclusiveMaximum")
                };
                let eq = if schema[exclusive] == true { "" } else { "=" };
                bounds.push(format!("{sign}{eq}{v}"));
            }
            ("string", "format") => {
                if let Some(s) = format_constraint(schema, imports) {
                    terms.push(s.into());
                }
            }
            ("string", "pattern") => terms.push(format!("=~{v}")),
            ("string", "minLength" | "maxLength")
            | ("object", "minProperties" | "maxProperties")
            | ("array", "minItems" | "maxItems") => {
                let (pkg, noun) = match ty {
                    "string" => ("strings", "Runes"),
                    "object" => ("struct", "Fields"),
                    _ => ("list", "Items"),
                };
                imports.insert(pkg);
                let side = if key.starts_with("min") { "Min" } else { "Max" };
                terms.push(format!("{pkg}.{side}{noun}({v})"));
            }
            _ => (),
        }
    }
    terms.extend(bounds);
    if terms.len() == start && matches!(ty, "string" | "number") && schema.get("enum").is_none() {
        terms.push(ty.to_owned());
    }
    Ok(())
}
