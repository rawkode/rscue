//! Render materialized records as CUE syntax. Keep labels, byte strings,
//! multiline strings and embedded structured data distinct.
use super::super::schema::{label, quoted};
use crate::target::materialized_to_cue_expr;
use rscue_core::MaterializedValue as Value;
use rscue_stdlib::{json_fmt::unmarshal_json, yaml::unmarshal_yaml};
use std::collections::{BTreeSet, HashMap};

pub(super) struct Literals {
    recursive: bool,
    heading: String,
    imports: BTreeSet<&'static str>,
    comments: HashMap<String, String>,
    numbers: HashMap<String, String>,
}

impl Literals {
    pub fn new(recursive: bool, yaml: Option<&str>) -> Self {
        let mut comments = HashMap::new();
        let mut numbers = HashMap::new();
        let mut known = BTreeSet::new();
        if let Some(text) = yaml {
            for line in text.lines() {
                // Preserve end-of-line comments on plain mapping labels.
                let Some((name, rest)) = line.trim_start().split_once(':') else {
                    continue;
                };
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                {
                    continue;
                }
                if !known.insert(name) {
                    // No reliable source location for duplicate or nested
                    // fields sharing a name. Use the decoded value instead.
                    comments.remove(name);
                    numbers.remove(name);
                    continue;
                }
                let (value, comment) = yaml_parts(rest);
                if let Some(comment) = comment {
                    comments.insert(name.to_owned(), format!("//{}", comment.trim_end()));
                }
                if let Some(number) = yaml_number(value.trim()) {
                    numbers.insert(name.to_owned(), number);
                }
            }
        }
        Self {
            recursive,
            heading: yaml.map(yaml_heading).unwrap_or_default(),
            imports: BTreeSet::new(),
            comments,
            numbers,
        }
    }

    pub fn preamble(&self, package: Option<&str>) -> String {
        let mut out = package
            .map(|p| format!("package {p}\n\n"))
            .unwrap_or_default();
        if self.imports.len() > 1 {
            out.push_str("import (\n");
        }
        for name in &self.imports {
            if self.imports.len() == 1 {
                out.push_str("import ");
            }
            out.push_str(&format!("\"encoding/{name}\"\n"));
        }
        if self.imports.len() > 1 {
            out.push_str(")\n");
        }
        if !self.imports.is_empty() {
            out.push('\n');
        }
        out
    }

    pub fn render(&mut self, v: &Value, root: bool, shorthand: bool) -> String {
        let heading = std::mem::take(&mut self.heading);
        if heading.is_empty() || matches!(v, Value::Disjunction { .. }) {
            return self.value(v, root, shorthand, 0);
        }
        if matches!(v, Value::Struct(st) if !st.fields.is_empty()) && !root {
            let body = self.value(v, true, false, 0);
            return format!("{{\n{heading}{body}\n}}");
        }
        format!("{heading}{}", self.value(v, root, shorthand, 0))
    }

    fn value(&mut self, v: &Value, root: bool, shorthand: bool, depth: usize) -> String {
        match v {
            Value::Struct(st) if st.fields.is_empty() => "{}".into(),
            Value::Struct(st) => {
                let mut entries = Vec::with_capacity(st.fields.len());
                for (key, (_, child)) in &st.fields {
                    let name = label(key);
                    if self.recursive
                        && depth < 64
                        && let Value::String(Some(text)) = child
                        && let Some((codec, obj)) = nested(text)
                    {
                        self.imports.insert(codec);
                        let safe = key
                            .chars()
                            .map(|c| if c.is_alphanumeric() { c } else { '_' })
                            .collect::<String>();
                        let mut alias = format!("_cue_{safe}");
                        while st.fields.contains_key(&alias)
                            || entries
                                .iter()
                                .any(|s: &String| s.starts_with(&format!("let {alias} ")))
                        {
                            alias.push('_');
                        }
                        entries.push(format!("{name}: {codec}.Marshal({alias})"));
                        let nested = self.value(&obj, false, false, depth + 1);
                        let text = if codec == "yaml" && matches!(obj, Value::List(_)) {
                            let Value::List(list) = &obj else {
                                unreachable!()
                            };
                            let items = list
                                .elements
                                .iter()
                                .map(|v| self.value(v, false, false, depth + 1))
                                .collect::<Vec<_>>();
                            format!("[\n{},\n]", items.join(",\n"))
                        } else {
                            nested
                        };
                        entries.push(format!("let {alias} = {text}"));
                        continue;
                    }
                    let mut field = format!("{name}:");
                    let comment = self.comments.get(key).cloned();
                    let inner =
                        if let Some(n) = self.numbers.get(key).filter(|s| same_number(s, child)) {
                            n.clone()
                        } else {
                            self.value(child, false, true, depth + 1)
                        };
                    if let Some(comment) = comment {
                        if matches!(child, Value::Struct(_)) && !inner.starts_with('{') {
                            field.push_str(&format!(" {comment}\n{inner}"));
                        } else {
                            field.push_str(&format!(" {inner} {comment}"));
                        }
                    } else {
                        field.push(' ');
                        field.push_str(&inner);
                    }
                    entries.push(field);
                }
                let body = entries.join("\n");
                if root || shorthand && entries.len() == 1 {
                    body
                } else if entries.len() == 1 && !body.contains('\n') {
                    format!("{{{body}}}")
                } else {
                    format!("{{\n{body}\n}}")
                }
            }
            Value::List(list) => {
                let items = list
                    .elements
                    .iter()
                    .map(|child| self.value(child, false, false, depth + 1))
                    .collect::<Vec<_>>();
                format!("[{}]", items.join(", "))
            }
            Value::String(Some(s)) => string(s, '"'),
            Value::Bytes(Some(bytes))
                if let Ok(s) = std::str::from_utf8(bytes)
                    && s.contains('\n')
                    && !s.contains('\r')
                    && !s.contains('\0') =>
            {
                string(s, '\'')
            }
            _ => materialized_to_cue_expr(v),
        }
    }
}

fn nested(s: &str) -> Option<(&'static str, Value)> {
    let text = s.trim();
    if text.starts_with(['[', '{'])
        && let Ok(v @ (Value::Struct(_) | Value::List(_))) = unmarshal_json(text.as_bytes())
    {
        return Some(("json", v));
    }
    if text.contains('\n')
        && let Ok(v @ (Value::Struct(_) | Value::List(_))) = unmarshal_yaml(text.as_bytes())
    {
        return Some(("yaml", v));
    }
    None
}

fn string(text: &str, quote: char) -> String {
    let multiline = text.contains('\n');
    if quote == '"'
        && (text.chars().any(|c| c.is_control() && c != '\n')
            || !multiline && !text.contains(['"', '\\']))
    {
        return quoted(text);
    }
    let delim = quote.to_string().repeat(if multiline { 3 } else { 1 });
    let mut hashes = String::new();
    while text.contains(&format!("{delim}{hashes}")) || text.contains(&format!("\\{hashes}")) {
        hashes.push('#');
    }
    if multiline {
        format!("{hashes}{delim}\n{text}\n{delim}{hashes}")
    } else {
        format!("{hashes}{delim}{text}{delim}{hashes}")
    }
}

// Recover a YAML spelling only if the corresponding CUE number has exactly
// the decoded value. Never use an untrusted scalar as a CUE expression.
fn yaml_number(raw: &str) -> Option<String> {
    let tagged = raw.strip_prefix("!!float ");
    let text = tagged.unwrap_or(raw).trim_start();
    let digits = text.trim_start_matches(['-', '+']);
    if digits.is_empty()
        || !digits
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'e' | b'E' | b'.'))
    {
        return None;
    }
    let number = if digits.len() > 1
        && digits.starts_with('0')
        && digits.bytes().all(|b| matches!(b, b'0'..=b'7'))
    {
        let sign = if text.starts_with('-') { "-" } else { "" };
        format!("{sign}0o{}", &digits[1..])
    } else {
        text.to_string()
    };
    if tagged.is_some() && !number.contains(['e', 'E', '.']) {
        Some(format!("number & {number}"))
    } else {
        Some(number)
    }
}

fn same_number(raw: &str, value: &Value) -> bool {
    use rscue_core::{parse_cue_float, parse_cue_int};
    match value {
        Value::Int(Some(n)) => {
            parse_cue_int(raw.strip_prefix("number & ").unwrap_or(raw)).is_ok_and(|i| &i == n)
        }
        Value::Float(Some(f)) => parse_cue_float(raw).is_ok_and(|v| &v == f),
        _ => false,
    }
}

// Preserve a single document's introductory comments. A stream may be
// filtered or regrouped, so never move a heading across document markers.
fn yaml_heading(src: &str) -> String {
    let mut heading = String::new();
    let mut started = false;
    let mut content = false;
    for line in src.trim_start_matches('\u{feff}').lines() {
        let mut text = line.trim();
        if line.starts_with("---")
            && (text == "---" || text.starts_with("--- ") || text.starts_with("---\t"))
        {
            if started || content {
                return String::new();
            }
            started = true;
            text = text[3..].trim_start();
        }
        if text.is_empty() || content {
            continue;
        }
        if let Some(comment) = text.strip_prefix('#') {
            heading.push_str("//");
            heading.push_str(comment);
            heading.push('\n');
        } else if heading.is_empty() {
            return heading;
        } else {
            content = true;
        }
    }
    heading
}

fn yaml_parts(text: &str) -> (&str, Option<&str>) {
    let mut quote = None;
    let mut escape = false;
    let mut space = true;
    for (i, ch) in text.char_indices() {
        if escape {
            escape = false;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if q == '"' && ch == '\\' {
                escape = true;
            }
        } else if ch == '#' && space {
            return (&text[..i], Some(&text[i + 1..]));
        } else if matches!(ch, '\'' | '"') && space {
            quote = Some(ch);
        }
        space = ch.is_whitespace();
    }
    (text, None)
}
