//! Resolve local schema references without walking arbitrary data under e.g. enum or default.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::emitter::merge;
use super::{SchemaError, invalid};

pub(super) const ROOT: &str = "#/components/schemas/";

pub(super) fn resolve(
    mut definitions: BTreeMap<String, Value>,
    prefix: &str,
    expand: bool,
) -> Result<BTreeMap<String, Value>, SchemaError> {
    let names: BTreeSet<_> = definitions.keys().cloned().collect();
    let mut refs = References {
        prefix,
        names,
        aliases: BTreeSet::new(),
        originals: expand.then(|| definitions.clone()),
        active: Vec::new(),
        // A short acyclic graph can still expand into an exponentially large document.
        remaining: 1_000_000,
    };
    for (name, schema) in &mut definitions {
        refs.active.push(name.clone());
        refs.visit(schema)?;
        refs.active.pop();
    }
    for name in refs.aliases {
        definitions.insert(format!("{prefix}.{name}"), definitions[&name].clone());
    }
    Ok(definitions)
}

struct References<'a> {
    prefix: &'a str,
    names: BTreeSet<String>,
    aliases: BTreeSet<String>,
    originals: Option<BTreeMap<String, Value>>,
    active: Vec<String>,
    remaining: usize,
}

impl References<'_> {
    fn visit(&mut self, value: &mut Value) -> Result<(), SchemaError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("OpenAPI schema expansion limit exceeded"))?;
        if let Some(name) = value
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|s| s.strip_prefix(ROOT))
        {
            if !self.names.contains(name) {
                return Err(invalid(format!("undefined OpenAPI schema #{name}")));
            }
            if let Some(defs) = &self.originals {
                if self.active.iter().any(|s| s == name) {
                    return Err(invalid(format!(
                        "cannot expand cyclic reference to #{name}"
                    )));
                }
                if self.active.len() >= 128 {
                    return Err(invalid("OpenAPI reference depth limit exceeded"));
                }
                self.active.push(name.to_owned());
                let mut expanded = defs[name].clone();
                // An expanded property keeps its own documentation, not
                // the description of the component it refers to.
                if let Some(object) = expanded.as_object_mut() {
                    object.shift_remove("description");
                }
                self.visit(&mut expanded)?;
                self.active.pop();
                value.as_object_mut().unwrap().shift_remove("$ref");
                merge(value, expanded);
                return Ok(());
            } else if !self.prefix.is_empty() {
                self.aliases.insert(name.to_owned());
                value["$ref"] = Value::String(format!("{ROOT}{}.{name}", self.prefix));
            }
        }
        if let Some(props) = value.get_mut("properties").and_then(Value::as_object_mut) {
            for child in props.values_mut() {
                self.visit(child)?;
            }
        }
        for key in ["items", "additionalProperties", "not", "if", "then", "else"] {
            if let Some(child) = value.get_mut(key) {
                self.visit(child)?;
            }
        }
        for key in ["allOf", "oneOf", "anyOf", "prefixItems", "items"] {
            if let Some(items) = value.get_mut(key).and_then(Value::as_array_mut) {
                for child in items {
                    self.visit(child)?;
                }
            }
        }
        Ok(())
    }
}

pub(super) type Path = Vec<String>;
pub(super) type Bindings<'a> = BTreeMap<Path, &'a Value>;

pub(super) fn index<'a>(
    shape: &'a Value,
    path: &mut Path,
    bindings: &mut Bindings<'a>,
) -> Result<(), SchemaError> {
    for key in ["properties", "$defs"] {
        if let Some(map) = shape.get(key).and_then(Value::as_object) {
            for (name, child) in map {
                path.push(name.clone());
                if bindings.insert(path.clone(), child).is_some() {
                    return Err(invalid(format!("ambiguous schema label {name:?}")));
                }
                index(child, path, bindings)?;
                path.pop();
            }
        }
    }
    Ok(())
}

/// Keep the name used by the selector as well as the definition that
/// supplies its constraints. For example, if `wrapper: #Record`, then
/// `wrapper.id` is emitted under that name and reads `#Record.id`.
fn lexical(scope: &[String], name: &str, bindings: &Bindings<'_>) -> Result<Path, SchemaError> {
    let mut components = name.split('.').map(str::trim);
    let first = components.next().unwrap_or_default();
    let mut candidate = scope.to_vec();
    loop {
        candidate.push(first.to_owned());
        if bindings.contains_key(&candidate) {
            candidate.extend(components.map(str::to_owned));
            return Ok(candidate);
        }
        candidate.pop();
        if candidate.pop().is_none() {
            return Err(invalid(format!("undefined schema reference {name:?}")));
        }
    }
}

pub(super) fn lookup(
    scope: &[String],
    name: &str,
    bindings: &Bindings<'_>,
) -> Result<Path, SchemaError> {
    let mut path = lexical(scope, name, bindings)?;
    // References to a complete alias stay intact. Only cross an alias
    // when more selectors remain. Detect cycles without recursive calls.
    let mut seen = BTreeSet::new();
    while !bindings.contains_key(&path) {
        let Some((end, reference)) = (1..path.len()).rev().find_map(|end| {
            let reference = bindings.get(&path[..end])?.get("$ref")?.as_str()?;
            Some((end, reference))
        }) else {
            return Err(invalid(format!("undefined schema reference {name:?}")));
        };
        if !seen.insert(path[..end].to_vec()) {
            return Err(invalid(format!("cyclic schema selector {name:?}")));
        }
        let mut target = lexical(&path[..end - 1], reference, bindings)?;
        target.extend(path.drain(end..));
        path = target;
    }
    Ok(path)
}

// Only descend into schema-bearing keywords. Defaults and constants can
// themselves contain a string named "$ref" and must be left untouched.
pub(super) fn visit(
    node: &mut Value,
    path: &mut Path,
    json_schema: bool,
    reference: &mut impl FnMut(&[String], &str) -> Result<String, SchemaError>,
) -> Result<(), SchemaError> {
    let Some(object) = node.as_object_mut() else {
        return Ok(());
    };
    object.shift_remove("$defs");
    if json_schema {
        object.shift_remove("default");
        super::json::normalize_object(object);
        if object.is_empty() {
            *node = Value::Bool(true);
            return Ok(());
        }
    }
    if let Some(Value::String(raw)) = object.get_mut("$ref") {
        let scope = &path[..path.len().saturating_sub(1)];
        *raw = reference(scope, raw)?;
    }
    if json_schema && let Some(Value::Array(required)) = object.get_mut("required") {
        required.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    for keyword in ["properties", "patternProperties"] {
        if let Some(Value::Object(fields)) = object.get_mut(keyword) {
            if json_schema {
                fields.sort_keys();
            }
            for (name, child) in fields {
                path.push(name.clone());
                visit(child, path, json_schema, reference)?;
                path.pop();
            }
        }
    }
    for keyword in [
        "additionalProperties",
        "items",
        "not",
        "if",
        "then",
        "else",
        "allOf",
        "anyOf",
        "oneOf",
        "prefixItems",
    ] {
        if let Some(child) = object.get_mut(keyword) {
            if let Some(children) = child.as_array_mut() {
                for entry in children {
                    visit(entry, path, json_schema, reference)?;
                }
            } else {
                visit(child, path, json_schema, reference)?;
            }
        }
    }
    Ok(())
}

/// Select the definitions at the requested document root. A scalar selection
/// produces an empty component set. An alias can refer to another struct
/// whose public fields must still be checked as OpenAPI top-level fields.
fn selected_scope(bindings: &Bindings<'_>, selector: Option<&str>) -> Result<Path, SchemaError> {
    let Some(name) = selector.map(str::trim).filter(|s| !s.starts_with('{')) else {
        return Ok(Vec::new());
    };
    let mut path = lookup(&[], name, bindings)?;
    let mut seen = BTreeSet::new();
    loop {
        let node = bindings[&path];
        if let Some(first) = node
            .get("required")
            .and_then(Value::as_array)
            .and_then(|req| req.first())
            .and_then(Value::as_str)
        {
            return Err(invalid(format!(
                "openapi: unsupported top-level field {first:?}"
            )));
        }
        let Some(reference) = node.get("$ref").and_then(Value::as_str) else {
            break;
        };
        if !seen.insert(path.clone()) {
            return Err(invalid(format!("cyclic schema selector {name:?}")));
        }
        path.pop();
        path = lookup(&path, reference, bindings)?;
    }
    Ok(path)
}

/// Link regular fields and nested definitions using the same lexical scopes
/// as JSON Schema. Every emitted pointer has a matching component, including
/// references to a field of another component or to an enclosing sibling.
pub(super) fn components(
    document: &Value,
    selector: Option<&str>,
    selection: Option<BTreeSet<String>>,
    all_schemas: bool,
) -> Result<BTreeMap<String, Value>, SchemaError> {
    let mut bindings = Bindings::new();
    index(document, &mut Vec::new(), &mut bindings)?;
    let scope = selected_scope(&bindings, selector)?;
    let mut pending = BTreeSet::new();
    for path in bindings.keys() {
        let name = path.last().unwrap();
        if !name.starts_with('#') {
            continue;
        }
        if (path.len() == 1 && all_schemas)
            || (path.starts_with(&scope)
                && path.len() == scope.len() + 1
                && selection.as_ref().is_none_or(|s| s.contains(name)))
        {
            pending.insert((path.clone(), path.clone()));
        }
    }
    let component_name = |path: &[String]| {
        let relative = path
            .strip_prefix(scope.as_slice())
            .filter(|items| !items.is_empty())
            .unwrap_or(path);
        relative
            .iter()
            .map(|name| name.trim_start_matches('#'))
            .collect::<Vec<_>>()
            .join(".")
    };
    let mut components = BTreeMap::new();
    let mut seen = BTreeSet::new();
    while let Some((alias, mut path)) = pending.pop_first() {
        if !seen.insert(alias.clone()) {
            continue;
        }
        let mut schema = bindings[&path].clone();
        visit(&mut schema, &mut path, false, &mut |parent, reference| {
            let target = lookup(parent, reference, &bindings)?;
            let visible = if reference.contains('.') {
                lexical(parent, reference, &bindings)?
            } else {
                target.clone()
            };
            let name = component_name(&visible);
            pending.insert((visible, target));
            Ok(format!("{ROOT}{name}"))
        })?;
        let name = component_name(&alias);
        if components.insert(name.clone(), schema).is_some() {
            return Err(invalid(format!("ambiguous OpenAPI component {name:?}")));
        }
    }
    Ok(components)
}
