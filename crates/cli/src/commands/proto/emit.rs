//! Translate descriptors through their source locations. Field, enum, oneof
//! and nested message declarations live in separate descriptor arrays.
use prost_types::{
    DescriptorProto as Message, EnumDescriptorProto as Enum, FieldDescriptorProto as Field,
    field_descriptor_proto::{Label, Type},
    source_code_info::Location,
};
use std::collections::{BTreeMap, HashMap};

use super::super::schema::{format as format_cue, label, quoted};
use super::{CliError, File, Graph, plain};

pub(super) fn convert(
    graph: &Graph,
    file: &File,
    definition: bool,
    json: bool,
) -> Result<String, CliError> {
    let desc = &file.descriptor;
    let locations = desc
        .source_code_info
        .iter()
        .flat_map(|info| &info.location)
        .map(|loc| (loc.path.as_slice(), loc))
        .collect();
    let mut emitter = Emitter {
        graph,
        file,
        definition,
        json,
        locations,
        imports: vec![],
        scopes: vec![],
    };
    let mut parts = vec![];
    for (i, m) in desc.message_type.iter().enumerate() {
        let path = [4, i as i32];
        parts.push((emitter.location(&path), emitter.message(&path, m)?));
    }
    for (i, e) in desc.enum_type.iter().enumerate() {
        let path = [5, i as i32];
        parts.push((emitter.location(&path), emitter.enumeration(&path, e)));
    }
    let body = emitter.join(parts);
    let mut out = format!("{}package {}\n", emitter.comments(&[2]), file.package);
    if let [single] = &emitter.imports[..] {
        out.push_str(&format!("\nimport {single}\n"));
    } else if !emitter.imports.is_empty() {
        out.push_str(&format!("\nimport (\n{}\n)\n", emitter.imports.join("\n")));
    }
    if !body.is_empty() {
        out.push('\n');
        out.push_str(&body);
    }
    format_cue(&out)
}

struct Emitter<'a> {
    graph: &'a Graph,
    file: &'a File,
    definition: bool,
    json: bool,
    locations: HashMap<&'a [i32], &'a Location>,
    imports: Vec<String>,
    scopes: Vec<&'a Message>,
}

type Position = (i32, i32, i32);
impl<'a> Emitter<'a> {
    fn location(&self, path: &[i32]) -> Position {
        let Some(span) = self.locations.get(path).map(|l| &l.span) else {
            return (i32::MAX, 0, i32::MAX);
        };
        (
            span[0],
            span[1],
            if span.len() > 3 { span[2] } else { span[0] },
        )
    }

    fn comments(&self, path: &[i32]) -> String {
        self.locations
            .get(path)
            .and_then(|l| l.leading_comments.as_deref())
            .unwrap_or_default()
            .lines()
            .map(|s| format!("//{}\n", s.trim_end()))
            .collect()
    }

    fn join(&self, mut parts: Vec<(Position, String)>) -> String {
        parts.sort_by_key(|part| part.0);
        let mut out = String::new();
        let mut last = 0i32;
        for ((line, _, end), text) in parts {
            if !out.is_empty() {
                out.push('\n');
                if text.starts_with("//")
                    || (!self.definition
                        && (line > last.saturating_add(1)
                            || (text.starts_with('#')
                                && text.lines().next().is_some_and(|line| {
                                    line.ends_with(": {") || line.ends_with(": {}")
                                })
                                && out.ends_with('}'))))
                {
                    out.push('\n');
                }
            }
            out.push_str(&text);
            last = end;
        }
        out
    }

    fn message(&mut self, path: &[i32], message: &'a Message) -> Result<String, CliError> {
        self.scopes.push(message);
        let mut parts = vec![];
        let mut groups = BTreeMap::<i32, Vec<String>>::new();
        for (i, f) in message.field.iter().enumerate() {
            let key = [path, &[2, i as i32]].concat();
            let oneof = f.oneof_index.filter(|_| !f.proto3_optional());
            let field = self.field(message, f, oneof.is_none())?;
            let text = format!("{}{field}", self.comments(&key));
            if let Some(group) = oneof {
                groups.entry(group).or_default().push(text);
            } else {
                parts.push((self.location(&key), text));
            }
        }
        let flat = self.definition
            && groups.len() == 1
            && parts.is_empty()
            && message.nested_type.is_empty()
            && message.enum_type.is_empty();
        for (group, fields) in groups {
            let key = [path, &[8, group]].concat();
            let mut text = if self.definition {
                String::new()
            } else {
                self.comments(&key)
            };
            text.push_str("{}");
            for field in fields {
                let fits = self.definition
                    && !field.contains('\n')
                    && text.rsplit('\n').next().unwrap_or("").len() + field.len() + 5 < 80;
                if fits {
                    text.push_str(&format!(" | {{{field}}}"));
                } else {
                    text.push_str(&format!(" | {{\n{field}\n}}"));
                }
            }
            let position = if self.definition {
                (-1, group, -1)
            } else {
                self.location(&key)
            };
            parts.push((position, text));
        }
        for (i, m) in message.nested_type.iter().enumerate() {
            if is_map(m) {
                continue;
            }
            let key = [path, &[3, i as i32]].concat();
            parts.push((self.location(&key), self.message(&key, m)?));
        }
        for (i, e) in message.enum_type.iter().enumerate() {
            let key = [path, &[4, i as i32]].concat();
            parts.push((self.location(&key), self.enumeration(&key, e)));
        }
        let shorthand = self.definition
            && parts.len() == 1
            && !parts[0].1.contains('\n')
            && !parts[0].1.starts_with("//");
        self.scopes.pop();
        let body = self.join(parts);
        let inner = if body.is_empty() {
            "{}".into()
        } else if flat || shorthand {
            body
        } else {
            format!("{{\n{body}\n}}")
        };
        Ok(format!(
            "{}#{}: {inner}",
            self.comments(path),
            message.name()
        ))
    }

    fn enumeration(&self, path: &[i32], e: &Enum) -> String {
        let mut out = format!("{}#{}:", self.comments(path), e.name());
        let mut variants = vec![];
        let mut constants = vec![];
        let mut values = vec![];
        for (i, v) in e.value.iter().enumerate() {
            let name = v.name();
            let n = v.number();
            let doc = self.comments(&[path, &[2, i as i32]].concat());
            values.push(format!("{name}: {n}"));
            if self.definition {
                variants.push(format!("{{\n{doc}\"{name}\"\n#enumValue: {n}\n}}"));
            } else if self.json {
                variants.push(format!("{doc}{{\"{name}\", #enumValue: {n}}}"));
            } else {
                variants.push(format!("#{name}"));
                constants.push(format!("{doc}#{name}: {n}"));
            }
        }
        if self.definition {
            out.push_str(&format!(" {}\n", variants.join(" | ")));
        } else if self.json {
            out.push_str(&format!(" {}\n\n", variants.join(" |\n")));
        } else {
            out.push_str(&format!(
                "\n{}\n\n{}\n\n",
                variants.join(" |\n"),
                constants.join("\n")
            ));
        }
        let value = if values.len() == 1 {
            values.pop().unwrap()
        } else {
            format!("{{\n{}\n}}", values.join("\n"))
        };
        out.push_str(&format!("#{}_value: {value}", e.name()));
        out
    }

    fn field(&mut self, m: &Message, f: &Field, optional: bool) -> Result<String, CliError> {
        let name = camel(f.name());
        let mut original = type_name(f);
        let ty = if let Some(entry) = m
            .nested_type
            .iter()
            .find(|t| is_map(t) && t.name() == original)
        {
            let [key, value] = &entry.field[..] else {
                return Err(plain("malformed map descriptor"));
            };
            original = format!("map[{}]{}", type_name(key), type_name(value));
            format!("{{[string]: {}}}", self.resolve(&type_name(value))?)
        } else {
            let ty = self.resolve(&original)?;
            if f.label() == Label::Repeated {
                format!("[...{ty}]")
            } else {
                ty
            }
        };
        let mut attributes = vec![f.number().to_string(), original];
        if name != f.name() {
            attributes.push(format!("name={}", f.name()));
        }
        if let Some(value) = &f.default_value {
            let value = if matches!(f.r#type(), Type::String | Type::Bytes) {
                quoted(value)
            } else {
                value.clone()
            };
            attributes.push(quoted(&format!("default={value}")));
        }
        if let Some(json_name) = &f.json_name {
            let value = format!("json_name={}", quoted(json_name));
            attributes.push(if value.contains("\"#") {
                quoted(&value)
            } else {
                format!("#\"{value}\"#")
            });
        }
        let mark = if optional { "?" } else { "" };
        Ok(format!(
            "{}{mark}: {ty} @protobuf({})",
            label(&name),
            attributes.join(",")
        ))
    }

    fn add_import(&mut self, path: &str) {
        let path = quoted(path);
        if !self.imports.contains(&path) {
            self.imports.push(path);
        }
    }

    fn resolve(&mut self, raw: &str) -> Result<String, CliError> {
        let name = raw.trim_start_matches('.');
        let ty = match name {
            "sint32" | "sfixed32" => "int32",
            "sint64" | "sfixed64" => "int64",
            "fixed32" => "uint32",
            "fixed64" => "uint64",
            "float" => "float32",
            "double" => "float64",
            "int32" | "int64" | "uint32" | "uint64" | "bool" | "string" | "bytes" => name,
            "google.protobuf.Timestamp" => {
                self.add_import("time");
                "time.Time"
            }
            "google.protobuf.Duration" => {
                self.add_import("time");
                "time.Duration"
            }
            "google.protobuf.Empty" => {
                self.add_import("struct");
                "struct.MaxFields(0)"
            }
            "google.protobuf.Struct" => "{...}",
            "google.protobuf.Value" => "_",
            "google.protobuf.ListValue" => "[...]",
            "google.protobuf.NullValue" => "null",
            "google.protobuf.FieldMask" => "string",
            "google.protobuf.Any" => "{\"@type\": string, ...}",
            "google.protobuf.StringValue" => "null | string",
            "google.protobuf.BytesValue" => "null | bytes",
            "google.protobuf.FloatValue" => "null | float32",
            "google.protobuf.DoubleValue" => "null | float64",
            "google.protobuf.Int32Value" => "null | int32",
            "google.protobuf.Int64Value" => "null | int64",
            "google.protobuf.UInt32Value" => "null | uint32",
            "google.protobuf.UInt64Value" => "null | uint64",
            "google.protobuf.BoolValue" => "null | bool",
            _ => {
                if !raw.starts_with('.')
                    && self
                        .scopes
                        .iter()
                        .rev()
                        .any(|m| contains(&m.nested_type, &m.enum_type, name))
                {
                    return Ok(format!("#{}", name.replace('.', ".#")));
                }
                for file in std::iter::once(self.file)
                    .chain(self.file.deps.iter().map(|p| &self.graph.files[p]))
                {
                    let desc = &file.descriptor;
                    let short = name
                        .strip_prefix(desc.package())
                        .and_then(|rest| rest.strip_prefix('.'))
                        .unwrap_or(name);
                    if !contains(&desc.message_type, &desc.enum_type, short) {
                        continue;
                    }
                    let reference = format!("#{}", short.replace('.', ".#"));
                    if file.import == self.file.import {
                        return Ok(reference);
                    }
                    let mut path = file.import.clone();
                    if path.rsplit('/').next() != Some(&file.package) {
                        path.push(':');
                        path.push_str(&file.package);
                    }
                    self.add_import(&path);
                    return Ok(format!("{}.{reference}", file.package));
                }
                return Err(plain(format!(
                    "{}: error parsing protobuf: name {raw:?} not found",
                    self.file.descriptor.name()
                )));
            }
        };
        Ok(ty.into())
    }
}

fn contains<'a>(mut messages: &'a [Message], mut enums: &'a [Enum], name: &str) -> bool {
    let mut segments = name.split('.').peekable();
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() && enums.iter().any(|e| e.name() == segment) {
            return true;
        }
        let Some(m) = messages.iter().find(|m| m.name() == segment && !is_map(m)) else {
            return false;
        };
        messages = &m.nested_type;
        enums = &m.enum_type;
    }
    true
}

fn type_name(f: &Field) -> String {
    f.type_name
        .clone()
        .unwrap_or_else(|| f.r#type().as_str_name()["TYPE_".len()..].to_ascii_lowercase())
}

fn is_map(m: &Message) -> bool {
    m.options.as_ref().is_some_and(|o| o.map_entry())
}

fn camel(input: &str) -> String {
    let mut upper = false;
    input
        .chars()
        .filter_map(|c| {
            if c == '_' {
                upper = true;
                None
            } else if std::mem::take(&mut upper) {
                Some(c.to_ascii_uppercase())
            } else {
                Some(c)
            }
        })
        .collect()
}
