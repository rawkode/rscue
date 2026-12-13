//! Resolve CUE names before assigning JSON Pointer names. Two templates can
//! each refer to a sibling named `x`. They must keep distinct targets even
//! when only one of the templates is selected for export.
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use rscue_core::{ValueKind, ValueView};
use rscue_parser::FieldConstraint;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use super::references::{Bindings, Path, index, lookup, visit};
use super::{SchemaError, invalid};

const ROOT: &str = "#/$defs/";

/// JSON Pointer escaping happens before encoding the URI fragment (RFC 6901).
const FRAGMENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'[')
    .add(b']')
    .add(b'{')
    .add(b'}')
    .add(b'|')
    .add(b'^')
    .add(b'\\');

/// Explicitly required properties remain required even when their schemas
/// supply defaults. Ordinary fields can be filled by a concrete CUE value.
pub(super) fn presence(
    constraint: FieldConstraint,
    value: Option<&dyn ValueView>,
    shape: &Value,
) -> FieldConstraint {
    if constraint != FieldConstraint::None {
        return constraint;
    }
    let supplied = value.is_some_and(|v| v.default_view().unwrap_or(v).is_concrete())
        || shape.get("const").is_some()
        || shape.get("default").is_some()
        || shape["type"] == "null"
        || shape["type"] == "array" && shape.get("prefixItems").is_none()
        || shape["type"] == "object"
            && shape.get("required").is_none()
            && shape.get("$ref").is_none();
    if supplied {
        FieldConstraint::Optional
    } else {
        FieldConstraint::None
    }
}

/// Use a computed result only if CUE resolved a scalar. Expressions that
/// depend on future data cannot be translated into a constant.
pub(super) fn constant(value: Option<&dyn ValueView>) -> Option<Value> {
    let v = value?;
    match v.kind() {
        ValueKind::Null => Some(Value::Null),
        ValueKind::String => Some(json!(v.as_str()?)),
        ValueKind::Bool => Some(json!(v.as_bool()?)),
        ValueKind::Int => serde_json::from_str(&v.as_int()?.to_string()).ok(),
        ValueKind::Float => serde_json::from_str(&v.as_float()?.to_plain_string()).ok(),
        _ => None,
    }
}

fn assign_names<'a>(paths: impl Iterator<Item = &'a Path>) -> BTreeMap<String, String> {
    let mut groups: BTreeMap<&str, Vec<&Path>> = BTreeMap::new();
    for path in paths {
        if let Some(name) = path.last() {
            groups
                .entry(name.trim_start_matches('#'))
                .or_default()
                .push(path);
        }
    }
    let mut names = BTreeMap::new();
    for (short, group) in groups {
        let unique = group.len() == 1;
        for path in group {
            let full = path.join(".");
            let name = if unique {
                short.to_owned()
            } else {
                full.clone()
            };
            names.insert(full, name);
        }
    }
    names
}

pub(super) fn finish(
    mut root: Value,
    definitions: BTreeMap<String, Value>,
    selection: Option<Value>,
    selector: Option<&str>,
    title: Option<&str>,
) -> Result<Value, SchemaError> {
    if !definitions.is_empty() {
        root["$defs"] = Value::Object(definitions.into_iter().collect());
    }
    let mut bindings = Bindings::new();
    index(&root, &mut Vec::new(), &mut bindings)?;
    let (mut shape, mut path) = match selector.map(str::trim) {
        None => (root.clone(), Vec::new()),
        Some(name) if name.starts_with('{') => (
            selection.ok_or_else(|| invalid("invalid schema selector"))?,
            Vec::new(),
        ),
        Some(name) => {
            let path = lookup(&[], name, &bindings)?;
            (bindings[&path].clone(), path)
        }
    };
    if selector.is_none()
        && let Some(title) = title
    {
        shape["description"] = Value::String(title.into());
    }
    let mut pending = BTreeSet::new();
    let mut resolved = BTreeMap::new();
    let link = |node: &mut Value, path: &mut Path, pending: &mut BTreeSet<Path>| {
        visit(node, path, true, &mut |scope, name| {
            let target = lookup(scope, name, &bindings)?;
            let qualified = target.join(".");
            pending.insert(target);
            Ok(qualified)
        })
    };
    link(&mut shape, &mut path, &mut pending)?;
    while let Some(mut key) = pending.pop_first() {
        if resolved.contains_key(&key) {
            continue;
        }
        let mut body = bindings[&key].clone();
        link(&mut body, &mut key, &mut pending)?;
        resolved.insert(key, body);
    }
    let names = assign_names(resolved.keys());
    let mut pointer = |_: &[String], name: &str| {
        let key = names
            .get(name)
            .ok_or_else(|| invalid(format!("unresolved schema reference {name}")))?;
        let token = key.replace('~', "~0").replace('/', "~1");
        Ok(format!("{ROOT}{}", utf8_percent_encode(&token, FRAGMENT)))
    };
    let mut defs = BTreeMap::new();
    for (mut key, mut value) in resolved {
        visit(&mut value, &mut key, true, &mut pointer)?;
        let name = names[&key.join(".")].clone();
        if defs.insert(name.clone(), value).is_some() {
            return Err(invalid(format!("duplicate schema name {name:?}")));
        }
    }
    visit(&mut shape, &mut path, true, &mut pointer)?;
    let mut result = json!({"$schema":"https://json-schema.org/draft/2020-12/schema"});
    if !defs.is_empty() {
        result["$defs"] = Value::Object(defs.into_iter().collect());
    }
    if shape != Value::Bool(true) {
        super::merge(&mut result, shape);
    }
    Ok(result)
}

/// Only normalize after merging every declaration of an object. Closed
/// objects with no allowed fields have exactly one value. A catch-all CUE
/// pattern also constrains explicitly named properties.
pub(super) fn normalize_object(object: &mut serde_json::Map<String, Value>) {
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return;
    }
    let Some(additional) = object.get("additionalProperties") else {
        return;
    };
    if additional == false
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "additionalProperties" | "description"))
    {
        object.shift_remove("type");
        object.shift_remove("additionalProperties");
        object.insert("const".into(), json!({}));
    } else if additional.is_object()
        && object.contains_key("properties")
        && !object.contains_key("patternProperties")
    {
        let schema = object.shift_remove("additionalProperties").unwrap();
        object.insert("patternProperties".into(), json!({"":schema}));
    }
}
