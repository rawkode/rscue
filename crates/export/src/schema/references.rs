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
