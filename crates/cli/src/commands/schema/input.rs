mod kubernetes;
pub(in crate::commands) use kubernetes::crd;

use std::collections::BTreeSet;
use std::path::Path;

use rscue_core::{decode_source, rawarg};
use rscue_evaluator::{CueEvaluator, EvalOptions};
use rscue_stdlib::{json_fmt::marshal_json, yaml::parse_yaml_documents};
use serde_json::Value;

use super::super::rewrite;
use super::{CliError, definition, format, label, literal, plain, quoted};
use crate::args::ConversionArgs;

/// Return None for ordinary data files. Explicit schema qualifiers work
/// independently of file extensions, including on stdin.
pub(in crate::commands) fn decode(
    cwd: &Path,
    inputs: &[String],
    args: &ConversionArgs,
) -> Result<Option<String>, CliError> {
    let mut mode = "";
    let mut schemas = vec![];
    let mut options = BTreeSet::new();
    let mut unsupported = false;
    for arg in inputs {
        let mut name = arg.as_str();
        if let Some((prefix, rest)) = name.split_once(':')
            && matches!(prefix.split('+').next(), Some("openapi" | "jsonschema"))
        {
            mode = prefix;
            name = rest;
            options.extend(prefix.split('+').skip(1));
            if name.is_empty() {
                continue;
            }
        }
        let path = if name == "-" {
            Path::new("-").to_path_buf()
        } else {
            cwd.join(rawarg::path(name))
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        if mode.is_empty() && !matches!(ext, "json" | "yaml" | "yml") {
            unsupported = true;
            continue;
        }
        if mode.is_empty() && !path.is_file() {
            return Ok(None);
        }
        let input = rewrite::input(&path)?;
        let text = decode_source(&input.bytes);
        let Some((data, openapi)) = read_schema(&text, name, mode, matches!(ext, "yaml" | "yml"))?
        else {
            return Ok(None);
        };
        schemas.push((data, openapi));
    }
    if schemas.is_empty() || unsupported {
        return Ok(None);
    }
    convert(&schemas, args, options.contains("openOnlyWhenExplicit")).map(Some)
}

/// A $schema property can also point to an application-specific schema.
fn is_meta_schema(uri: &str) -> bool {
    let Some((_, rest)) = uri.split_once("://") else {
        return false;
    };
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    host.split(':').next() == Some("json-schema.org")
        && path
            .split(['?', '#'])
            .next()
            .and_then(|s| s.rsplit('/').next())
            == Some("schema")
}

pub(crate) fn read_schema(
    text: &str,
    name: &str,
    mode: &str,
    yaml: bool,
) -> Result<Option<(Value, bool)>, CliError> {
    let options: BTreeSet<_> = mode.split('+').skip(1).collect();
    if mode.is_empty() && !text.contains("$schema") && !text.contains("openapi") {
        return Ok(None);
    }
    let data: Value = if options.contains("cue") {
        let result = CueEvaluator::new().eval_source(text, &EvalOptions::default())?;
        let json = rscue_export::export_json(&result.value)?;
        serde_json::from_str(&json).map_err(plain)?
    } else if options.contains("yaml") || yaml && !options.contains("json") {
        let docs = parse_yaml_documents(text.as_bytes()).map_err(plain)?;
        let first = docs.first().ok_or_else(|| plain("empty schema document"))?;
        serde_json::from_str(&marshal_json(first).map_err(plain)?).map_err(plain)?
    } else {
        serde_json::from_str(text).map_err(plain)?
    };
    let openapi = mode.starts_with("openapi")
        || mode.is_empty()
            && data["openapi"]
                .as_str()
                .is_some_and(|version| version.starts_with("3."))
            && data.pointer("/info/title").is_some_and(Value::is_string)
            && data.pointer("/info/version").is_some_and(Value::is_string);
    if mode.is_empty() && !openapi && !data["$schema"].as_str().is_some_and(is_meta_schema) {
        return Ok(None);
    }
    let strict = Strict {
        features: options.contains("strictFeatures") || options.contains("strict"),
        keywords: options.contains("strictKeywords")
            || options.contains("strict")
            || openapi
                && data["openapi"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("3.0")),
    };
    if strict.features || strict.keywords {
        strict.check(&data, text, name, openapi)?;
    }

    Ok(Some((data, openapi)))
}

pub(crate) fn convert(
    schemas: &[(Value, bool)],
    args: &ConversionArgs,
    explicit: bool,
) -> Result<String, CliError> {
    render(schemas, args, explicit, false)
}

pub(in crate::commands) fn import(
    schemas: &[(Value, bool)],
    args: &ConversionArgs,
    explicit: bool,
) -> Result<String, CliError> {
    render(schemas, args, explicit, true)
}

fn render(
    schemas: &[(Value, bool)],
    args: &ConversionArgs,
    explicit: bool,
    importing: bool,
) -> Result<String, CliError> {
    let mut context = Context {
        imports: BTreeSet::new(),
        explicit,
        mode: if importing {
            Mode::Import
        } else {
            Mode::Conversion
        },
    };
    let mut sections = Vec::new();
    let mut titles = vec![];
    let mut info = vec![];
    for (schema, openapi) in schemas {
        if *openapi {
            if let Some(title) = schema.pointer("/info/title").and_then(Value::as_str)
                && (args.package.is_some() || importing)
            {
                titles.push(comment(title));
            }
            if let Some(obj) = schema.get("info").and_then(Value::as_object) {
                info.push(obj);
            }
            if let Some(defs) = schema
                .pointer("/components/schemas")
                .and_then(Value::as_object)
            {
                let mut entries: Vec<_> = defs.iter().collect();
                entries.sort_by_key(|entry| entry.0);
                for (name, def) in entries {
                    sections.push(format!(
                        "{}: {}",
                        definition(name, true),
                        context.expression(def)?
                    ));
                }
            }
        } else {
            let doc = description(schema);
            if !doc.is_empty() {
                titles.push(doc);
            }
            let mut value = context.expression(schema)?;
            if args.placement.paths.is_empty() && value.starts_with('{') && value.ends_with('}') {
                value = value[1..value.len() - 1].trim().to_owned();
            }
            for path in args.placement.paths.iter().rev() {
                let key = path.trim().trim_end_matches(':');
                value = format!("{key}: {value}");
            }
            sections.push(value);
            if let Some(defs) = schema
                .get("$defs")
                .or_else(|| schema.get("definitions"))
                .and_then(Value::as_object)
            {
                for (name, def) in defs {
                    let doc = description(def);
                    let expr = context.expression(def)?;
                    sections.push(format!(
                        "{}{}: {expr}",
                        if doc.is_empty() {
                            String::new()
                        } else {
                            format!("{doc}\n")
                        },
                        definition(name, true)
                    ));
                }
            }
        }
    }
    if !info.is_empty() {
        let mut lines = vec![];
        for k in ["title", "version", "description"] {
            let values: Vec<_> = info
                .iter()
                .filter_map(|obj| obj.get(k)?.as_str())
                .map(|v| format!("*{} | string", quoted(v)))
                .collect();
            if values.is_empty() {
                continue;
            }
            let expr = if values.len() == 1 {
                values[0].clone()
            } else {
                format!("({})", values.join(") & ("))
            };
            lines.push(format!("{k}: {expr}"));
        }
        if !lines.is_empty() {
            sections.insert(0, format!("info: {{\n{}\n}}", lines.join("\n")));
        }
    }
    let mut text = titles.join("\n//\n");
    if !text.is_empty() {
        text.push('\n');
        if args.package.is_some() && !schemas[0].1
            || importing && schemas[0].1 && args.package.is_none()
        {
            text.push('\n');
        }
    }
    if let Some(package) = &args.package {
        text.push_str(&format!("package {package}\n\n"));
    }
    if !context.imports.is_empty() {
        for name in context.imports {
            text.push_str(&format!("import \"{name}\"\n"));
        }
        text.push('\n');
    }
    text.push_str(&sections.join(if importing { "\n\n" } else { "\n" }));
    format(&text)
}

fn comment(text: &str) -> String {
    text.lines()
        .map(|s| {
            if s.is_empty() {
                "//".into()
            } else {
                format!("// {s}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn description(schema: &Value) -> String {
    ["title", "description"]
        .into_iter()
        .filter_map(|k| schema.get(k)?.as_str())
        .map(comment)
        .collect::<Vec<_>>()
        .join("\n//\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Conversion,
    Import,
    Kubernetes { unary_eq: bool },
}

/// Only a direct field value may use the shorthand `outer: inner: value`.
/// List elements and operands of validators always need explicit braces.
#[derive(Clone, Copy)]
enum Position<'a> {
    Expression,
    Field,
    Resource(&'a str),
}

struct Context {
    imports: BTreeSet<&'static str>,
    explicit: bool,
    mode: Mode,
}
impl Context {
    fn expression(&mut self, schema: &Value) -> Result<String, CliError> {
        self.expression_at(schema, Position::Expression)
    }

    fn expression_at(
        &mut self,
        schema: &Value,
        position: Position<'_>,
    ) -> Result<String, CliError> {
        if let Some(yes) = schema.as_bool() {
            return Ok(if yes { "_" } else { "_|_" }.into());
        }
        if !schema.is_object() {
            return Err(plain("expected a schema object or boolean"));
        }
        let mut terms = vec![];
        let crd = matches!(self.mode, Mode::Kubernetes { .. });
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let Some(path) = ["#/$defs/", "#/definitions/", "#/components/schemas/"]
                .iter()
                .find_map(|p| reference.strip_prefix(*p))
            else {
                return Err(plain(format!("unsupported schema reference {reference:?}")));
            };
            // Decode the URI fragment first, then unescape each JSON
            // Pointer token. An escaped slash is part of the field name.
            let path = percent_encoding::percent_decode_str(path)
                .decode_utf8()
                .map_err(plain)?;
            let mut segments = path
                .split('/')
                .map(|s| s.replace("~1", "/").replace("~0", "~"));
            let mut target = definition(&segments.next().unwrap_or_default(), false);
            while let Some(keyword) = segments.next() {
                let segment = if keyword == "properties" {
                    segments
                        .next()
                        .ok_or_else(|| plain("missing property in schema reference"))?
                } else {
                    keyword
                };
                target.push_str(&format!("[{}]", quoted(&segment)));
            }
            terms.push(target);
        }
        if let Some(constant) = schema.get("const") {
            terms.push(literal(constant, false));
        }
        let mut ty = schema.get("type").and_then(Value::as_str);
        if crd {
            if schema.get("x-kubernetes-embedded-resource").is_some() {
                if ty.is_some_and(|t| t != "object") {
                    return Ok(kubernetes::DISALLOWED.into());
                }
                ty = Some("object");
            }
            if schema.get("x-kubernetes-int-or-string").is_some() {
                match ty {
                    None => terms.push("int | string".into()),
                    Some("integer") => terms.push("int".into()),
                    Some("number") => ty = Some("integer"),
                    Some("string") => {}
                    Some(_) => return Ok(kubernetes::DISALLOWED.into()),
                }
            }
        }

        if let Some(values) = schema.get("enum").and_then(Value::as_array) {
            if let Mode::Kubernetes { unary_eq } = self.mode {
                let Some(expr) = kubernetes::enumeration(values, ty, unary_eq) else {
                    return Ok(kubernetes::DISALLOWED.into());
                };
                terms.push(expr);
            } else if values.is_empty() {
                return Ok("_|_".into());
            } else {
                terms.push(
                    values
                        .iter()
                        .map(|v| literal(v, false))
                        .collect::<Vec<_>>()
                        .join(" | "),
                );
            }
        }
        for (key, op) in [("allOf", " & "), ("anyOf", " | "), ("oneOf", " | ")] {
            if let Some(items) = schema.get(key).and_then(Value::as_array) {
                let values = items
                    .iter()
                    .map(|v| self.expression(v))
                    .collect::<Result<Vec<_>, _>>()?;
                if key == "oneOf" {
                    terms.push(format!("matchN(1, [{}])", values.join(", ")));
                } else if crd && key == "anyOf" {
                    terms.insert(0, format!("matchN(>=1, [{}])", values.join(", ")));
                } else if !values.is_empty() {
                    terms.push(values.join(op));
                }
            }
        }
        for key in ["dependentRequired", "dependentSchemas", "dependencies"] {
            if let Some(deps) = schema.get(key).and_then(Value::as_object) {
                for (trigger, rule) in deps {
                    let then = if let Some(required) = rule.as_array() {
                        let mut fields = Vec::new();
                        for name in required {
                            let name = name
                                .as_str()
                                .ok_or_else(|| plain("expected a dependent property name"))?;
                            fields.push(format!("{}!: _", label(name)));
                        }
                        fields.push("...".into());
                        format!("{{{}}}", fields.join(", "))
                    } else {
                        self.expression(rule)?
                    };
                    terms.push(format!(
                        "matchIf({{{}!: _, ...}}, {then}, _)",
                        label(trigger)
                    ));
                }
            }
        }
        if let Some(test) = schema.get("if") {
            let test = self.expression(test)?;
            let yes = self.expression(
                schema.get("then").unwrap_or(&Value::Bool(true)),
            )?;
            let no = self.expression(
                schema.get("else").unwrap_or(&Value::Bool(true)),
            )?;
            terms.push(format!("matchIf({test}, {yes}, {no})"));
        }
        if let Some(exclude) = schema.get("not") {
            terms.push(format!("matchN(0, [{}])", self.expression(exclude)?));
        }
        if let Some(choices) = schema.get("type").and_then(Value::as_array) {
            let mut values = vec![];
            for choice in choices {
                let mut sub = schema.clone();
                sub["type"] = choice.clone();
                values.push(self.expression(&sub)?);
            }
            return Ok(values.join(" | "));
        }
        if crd {
            kubernetes::constraints(schema, ty, &mut self.imports, &mut terms)?;
        }
        let position = match position {
            Position::Field if !terms.is_empty() || schema["nullable"] == true => Position::Expression,
            other => other,
        };
        let shape = match ty {
            Some("object") => self.object(schema, position)?,
            None if matches!(position, Position::Resource(_)) => self.object(schema, position)?,
            Some("array") => {
                let mut elems = vec![];
                if let Some(prefix) = schema
                    .get("prefixItems")
                    .or_else(|| schema.get("items"))
                    .and_then(Value::as_array)
                {
                    for item in prefix {
                        elems.push(self.expression(item)?);
                    }
                }
                let tail = schema
                    .get("items")
                    .filter(|v| !v.is_array())
                    .or_else(|| schema.get("additionalItems"));
                match tail {
                    Some(Value::Bool(false)) => {}
                    Some(item) if !item.is_boolean() => {
                        elems.push(format!("...{}", self.expression(item)?))
                    }
                    _ => elems.push("...".into()),
                }
                let mut array = format!("[{}]", elems.join(", "));
                if !crd {
                    for (k, func) in [("minItems", "MinItems"), ("maxItems", "MaxItems")] {
                        if let Some(n) = schema.get(k).and_then(Value::as_u64) {
                            self.imports.insert("list");
                            array.push_str(&format!(" & list.{func}({n})"));
                        }
                    }
                    if schema["uniqueItems"] == true {
                        self.imports.insert("list");
                        array.push_str(" & list.UniqueItems");
                    }
                }
                array
            }
            Some("integer" | "number" | "string") if crd => String::new(),
            Some("integer" | "number") => {
                let mut expr = numeric(schema, ty == Some("integer"), self.mode);
                if let Some(multiple) = schema.get("multipleOf") {
                    if !multiple.as_f64().is_some_and(|v| v > 0.) {
                        return Err(plain("multipleOf must be a positive number"));
                    }
                    self.imports.insert("math");
                    expr.push_str(&format!(" & math.MultipleOf({multiple})"));
                }
                expr
            }
            Some("boolean") => "bool".into(),
            Some("null") => "null".into(),
            Some("string") => {
                let mut parts = vec![];
                if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
                    parts.push(format!("=~{}", quoted(pattern)));
                }
                for (k, func) in [("minLength", "MinRunes"), ("maxLength", "MaxRunes")] {
                    if let Some(n) = schema.get(k).and_then(Value::as_u64) {
                        self.imports.insert("strings");
                        parts.push(format!("strings.{func}({n})"));
                    }
                }
                if parts.is_empty() {
                    "string".to_owned()
                } else {
                    parts.join(" & ")
                }
            }
            Some(other) if crd => return Err(plain(format!("unknown type {other:?}"))),
            Some(other) => return Err(plain(format!("unknown JSON Schema type {other:?}"))),
            // Type-specific keywords only constrain instances of that
            // type. For example minLength alone must accept numbers.
            None => {
                let mut union = vec!["null".to_owned(), "bool".to_owned()];
                let mut constrained = false;
                for (ty, base, keys) in [
                    (
                        "number",
                        "number",
                        &[
                            "minimum",
                            "maximum",
                            "exclusiveMinimum",
                            "exclusiveMaximum",
                            "multipleOf",
                        ][..],
                    ),
                    (
                        "string",
                        "string",
                        &["minLength", "maxLength", "pattern"][..],
                    ),
                    (
                        "array",
                        "[...]",
                        &[
                            "items",
                            "prefixItems",
                            "minItems",
                            "maxItems",
                            "uniqueItems",
                        ][..],
                    ),
                    (
                        "object",
                        "{...}",
                        &[
                            "properties",
                            "required",
                            "patternProperties",
                            "additionalProperties",
                            "minProperties",
                            "maxProperties",
                        ][..],
                    ),
                ] {
                    let mut sub = serde_json::json!({"type":ty});
                    let mut found = false;
                    for &key in keys {
                        if let Some(value) = schema.get(key) {
                            sub[key] = value.clone();
                            found = true;
                        }
                    }
                    if crd
                        && ty == "object"
                        && schema["x-kubernetes-preserve-unknown-fields"] == true
                    {
                        sub["x-kubernetes-preserve-unknown-fields"] = Value::Bool(true);
                        found = true;
                    }
                    constrained |= found;
                    union.push(if found {
                        self.expression(&sub)?
                    } else {
                        base.to_owned()
                    });
                }
                if constrained {
                    union.join(" | ")
                } else {
                    String::new()
                }
            }
        };
        if !shape.is_empty()
            && !(crd && schema.get("enum").is_some() && matches!(shape.as_str(), "bool" | "null"))
        {
            terms.push(shape);
        }
        let mut value = match terms.len() {
            0 => "_".to_owned(),
            1 => terms.pop().unwrap(),
            _ => terms
                .into_iter()
                .map(|term| {
                    if term.contains(" | ") {
                        format!("({term})")
                    } else {
                        term
                    }
                })
                .collect::<Vec<_>>()
                .join(" & "),
        };
        if schema["nullable"] == true {
            if crd {
                value = format!("null | {value}");
            } else {
                value.push_str(" | null");
            }
        }
        Ok(value)
    }

    fn object(&mut self, schema: &Value, position: Position<'_>) -> Result<String, CliError> {
        let mut lines = vec![];
        let crd = matches!(self.mode, Mode::Kubernetes { .. });
        if matches!(position, Position::Resource(_))
            || crd && schema.get("x-kubernetes-embedded-resource").is_some()
        {
            lines.push("_embeddedResource".to_owned());
        }
        for (key, name) in [("$schema", "schema"), ("$id", "id")] {
            if let Some(v) = schema.get(key).and_then(Value::as_str) {
                let suffix = if key == "$schema"
                    && !v.ends_with('#')
                    && ["draft-04", "draft-06", "draft-07"]
                        .iter()
                        .any(|draft| v.contains(draft))
                {
                    "#"
                } else {
                    ""
                };
                lines.push(format!(
                    "@jsonschema({name}={})",
                    quoted(&format!("{v}{suffix}"))
                ));
            }
        }
        let required = schema.get("required").and_then(Value::as_array);
        let mut seen = BTreeSet::new();
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, property) in properties {
                let doc = description(property);
                if !doc.is_empty() {
                    if !lines.is_empty() {
                        lines.push(String::new());
                    }
                    lines.push(doc);
                }
                let marker = if required.is_some_and(|r| r.iter().any(|v| v == key)) {
                    "!"
                } else {
                    "?"
                };
                let expr = self.expression_at(property, Position::Field)?;
                lines.push(format!("{}{marker}: {expr}", label(key)));
                seen.insert(key.as_str());
            }
        }
        for key in required.into_iter().flatten().filter_map(Value::as_str) {
            if !seen.contains(key) {
                lines.push(format!("{}!: _", label(key)));
            }
        }
        if let Some(patterns) = schema.get("patternProperties").and_then(Value::as_object) {
            for (pattern, sub) in patterns {
                lines.push(format!(
                    "[=~{}]: {}",
                    quoted(pattern),
                    self.expression(sub)?
                ));
            }
        }
        if let Position::Resource(fields) = position {
            lines.push(String::new());
            lines.push(fields.to_owned());
        }
        let extra = schema.get("additionalProperties");
        match extra {
            Some(v) if v.is_object() => {
                let mut excluding: Vec<_> = seen.into_iter().map(regex::escape).collect();
                let mut tests = vec![];
                if !excluding.is_empty() {
                    excluding.sort();
                    tests.push(format!(
                        "!~{}",
                        quoted(&format!("^({})$", excluding.join("|")))
                    ));
                }
                if let Some(patterns) = schema.get("patternProperties").and_then(Value::as_object) {
                    tests.extend(patterns.keys().map(|p| format!("!~{}", quoted(p))));
                }
                let filter = if tests.is_empty() {
                    "string".into()
                } else {
                    tests.join(" & ")
                };
                lines.push(format!(
                    "[{filter}]: {}",
                    self.expression(v)?
                ));
                if crd && schema["x-kubernetes-preserve-unknown-fields"] == true {
                    lines.push("...".into());
                }
            }
            Some(Value::Bool(false)) => {}
            None if self.explicit
                && !(crd && schema["x-kubernetes-preserve-unknown-fields"] == true) => {}
            _ => lines.push("...".into()),
        }
        if crd
            && matches!(position, Position::Field)
            && lines.len() == 1
            && schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|m| m.len() == 1)
        {
            return Ok(lines.pop().expect("one property"));
        }
        let body = if lines.len() <= 1 {
            format!("{{{}}}", lines.join(""))
        } else {
            format!("{{\n{}\n}}", lines.join("\n"))
        };
        let mut expr = if extra.is_some_and(|v| v == false) {
            format!("close({body})")
        } else {
            body
        };
        if crd {
            return Ok(expr);
        }
        for (k, func) in [
            ("minProperties", "MinFields"),
            ("maxProperties", "MaxFields"),
        ] {
            if let Some(n) = schema.get(k).and_then(Value::as_u64) {
                self.imports.insert("struct");
                expr.push_str(&format!(" & struct.{func}({n})"));
            }
        }
        Ok(expr)
    }
}

fn numeric(schema: &Value, integer: bool, mode: Mode) -> String {
    let unsigned = mode == Mode::Conversion
        && integer
        && schema.get("minimum").is_some_and(|v| v == 0)
        && schema["exclusiveMinimum"] != true;
    let mut terms = vec![
        if unsigned {
            "uint"
        } else if integer {
            "int"
        } else {
            "number"
        }
        .to_owned(),
    ];
    for (inclusive, exclusive, sign) in [
        ("minimum", "exclusiveMinimum", ">"),
        ("maximum", "exclusiveMaximum", "<"),
    ] {
        if let Some(limit) = schema.get(exclusive).filter(|v| v.is_number()) {
            terms.push(format!("{sign}{limit}"));
        } else if let Some(limit) = schema.get(inclusive).filter(|v| v.is_number()) {
            if unsigned && inclusive == "minimum" {
                continue;
            }
            let eq = if schema[exclusive] == true { "" } else { "=" };
            terms.push(format!("{sign}{eq}{limit}"));
        }
    }
    if mode == Mode::Import {
        terms[1..].reverse();
    }
    terms.join(" & ")
}

struct Strict {
    features: bool,
    keywords: bool,
}

impl Strict {
    fn check(&self, schema: &Value, text: &str, path: &str, openapi: bool) -> Result<(), CliError> {
        let mut queue = vec![];
        if openapi {
            if let Some(defs) = schema
                .pointer("/components/schemas")
                .and_then(Value::as_object)
            {
                queue.extend(defs.values());
            }
        } else {
            queue.push(schema);
        }
        let mut errors = vec![];
        while let Some(obj) = queue.pop() {
            let Some(obj) = obj.as_object() else {
                continue;
            };
            for (key, v) in obj {
                let error = match key.as_str() {
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependencies" | "dependentSchemas" => {
                        if let Some(map) = v.as_object() {
                            queue.extend(map.values());
                        }
                        continue;
                    }
                    "anyOf" | "oneOf" | "allOf" | "prefixItems" => {
                        if let Some(items) = v.as_array() {
                            queue.extend(items);
                        }
                        continue;
                    }
                    "additionalProperties"
                    | "additionalItems"
                    | "items"
                    | "if"
                    | "then"
                    | "else"
                    | "not" => {
                        queue.push(v);
                        continue;
                    }
                    "type" | "title" | "description" | "default" | "examples" | "example"
                    | "deprecated" | "readOnly" | "writeOnly" | "required" | "nullable"
                    | "const" | "enum" | "format" | "pattern" | "minLength" | "maxLength"
                    | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                    | "minItems" | "maxItems" | "uniqueItems" | "$schema" | "$id" | "$ref"
                    | "dependentRequired" | "multipleOf" | "minProperties" | "maxProperties"
                    | "$comment" => continue,
                    "xml"
                    | "$dynamicAnchor"
                    | "$dynamicRef"
                    | "$anchor"
                    | "contains"
                    | "unevaluatedProperties"
                    | "unevaluatedItems"
                    | "discriminator"
                    | "contentEncoding"
                    | "contentMediaType"
                    | "propertyNames"
                    | "minContains"
                    | "maxContains"
                    | "externalDocs"
                        if self.features =>
                    {
                        format!("keyword {key:?} not yet implemented")
                    }
                    "xml"
                    | "$dynamicAnchor"
                    | "$dynamicRef"
                    | "$anchor"
                    | "contains"
                    | "unevaluatedProperties"
                    | "unevaluatedItems"
                    | "discriminator"
                    | "contentEncoding"
                    | "contentMediaType"
                    | "propertyNames"
                    | "minContains"
                    | "maxContains"
                    | "externalDocs" => continue,
                    _ if key.starts_with("x-") || !self.keywords => continue,
                    _ => format!("unknown keyword {key:?}"),
                };
                let offset = text
                    .find(&quoted(key))
                    .map_or_else(|| text.find(key).unwrap_or(0), |i| i + 1);
                let (row, col) = rscue_loader::syntax::line_column(text, offset);
                let prefix = if path.starts_with(['.', '/']) || path == "-" {
                    ""
                } else {
                    "./"
                };
                errors.push((offset, format!("{error}:\n    {prefix}{path}:{row}:{col}")));
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        errors.sort_by_key(|e| e.0);
        Err(plain(
            errors
                .into_iter()
                .map(|(_, s)| s)
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }
}
