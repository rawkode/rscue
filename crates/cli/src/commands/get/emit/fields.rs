use super::super::options::tag;
use super::types::pointer;
use super::{
    BTreeMap, BTreeSet, CliError, Emitter, Expr, File, Package, comments, identifier, is_numeric,
    plain, schema, spelling, unquote,
};
use gosyn::ast::{Field, StructType};
use regex::Regex;
use std::sync::LazyLock;

fn tags(field: &Field) -> BTreeMap<String, String> {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"([^\s:"]+):("(?:\\.|[^"\\])*")"#).unwrap());
    let Some(raw) = &field.tag else {
        return BTreeMap::new();
    };
    TAG.captures_iter(&unquote(&raw.value))
        .map(|c| (c[1].to_owned(), unquote(&c[2])))
        .collect()
}

fn attribute(s: &str) -> String {
    if s.contains(['"', ')', '(', '\n', '\r']) || s.contains("//") || s.contains("/*") {
        schema::quoted(s)
    } else {
        s.into()
    }
}

fn marker(doc: &str, name: &str) -> bool {
    doc.lines()
        .any(|line| line.trim_start_matches('/').trim().split('=').next() == Some(name))
}

fn constraint(s: &str) -> bool {
    let mut diagnostics = rscue_core::VecDiagnosticSink::new();
    let _ = rscue_parser::parse_expr(rscue_core::FileId::new(0), s, &mut diagnostics);
    !s.is_empty() && diagnostics.diagnostics().is_empty()
}

impl<'a> Emitter<'a> {
    pub(super) fn structure(
        &mut self,
        p: &'a Package,
        file: &'a File,
        st: &'a StructType,
        top: bool,
        depth: usize,
    ) -> Result<Option<String>, CliError> {
        if self.unsupported(p, st) {
            return Ok(None);
        }
        if !top
            && let [field] = &st.fields[..]
            && field.name.is_empty()
            && let Some(name) = identifier(&field.typ)
            && self.encoding(p, name, 0).is_some()
            && let Some(reference) = self.ty(p, file, &field.typ, depth + 1)?
        {
            return Ok(Some(format!("{{{reference}}}")));
        }
        let rows = self.fields(p, file, st, depth, false)?;
        if rows.is_empty()
            && !st.fields.is_empty()
            && st
                .fields
                .iter()
                .all(|f| matches!(f.typ, Expr::TypeFunction(_) | Expr::TypeChannel(_)))
        {
            return Ok(None);
        }
        if rows.is_empty() {
            return Ok(Some("{}".into()));
        }
        if let [single] = &rows[..]
            && !single.contains('\n')
        {
            let is_field = single.contains(": ");
            if top && is_field {
                return Ok(Some(single.clone()));
            }
            if !top || !is_field {
                return Ok(Some(format!("{{{single}}}")));
            }
        }
        Ok(Some(format!("{{\n{}\n}}", rows.join("\n"))))
    }
}
struct Candidate<'a> {
    p: &'a Package,
    file: &'a File,
    field: &'a Field,
    name: &'a str,
    key: String,
    depth: usize,
    explicit: bool,
    through_pointer: bool,
    fallback: Option<&'a Expr>,
}

struct Embedded<'a> {
    field: &'a Field,
    end: usize,
}

#[derive(Default)]
struct Plan<'a> {
    fields: Vec<Candidate<'a>>,
    embedded: BTreeMap<usize, Embedded<'a>>,
    active: Vec<&'a StructType>,
}

impl Plan<'_> {
    // For identical names, the least nested field wins. Resolve a tie only
    // when one of the fields explicitly names the key in its struct tag.
    fn winners(&self) -> BTreeMap<&str, usize> {
        let mut best = BTreeMap::<&str, (usize, bool, Option<usize>)>::new();
        for (idx, c) in self.fields.iter().enumerate() {
            best.entry(&c.key)
                .and_modify(|(d, unnamed, selected)| {
                    match (c.depth, !c.explicit).cmp(&(*d, *unnamed)) {
                        std::cmp::Ordering::Less => {
                            *d = c.depth;
                            *unnamed = !c.explicit;
                            *selected = Some(idx);
                        }
                        std::cmp::Ordering::Equal => *selected = None,
                        _ => {}
                    }
                })
                .or_insert((c.depth, !c.explicit, Some(idx)));
        }
        best.into_iter()
            .filter_map(|(key, (_, _, idx))| idx.map(|i| (key, i)))
            .collect()
    }
}

impl<'a> Emitter<'a> {
    fn codec(&self, st: &StructType) -> &'a str {
        self.options
            .codecs
            .iter()
            .copied()
            .find(|c| st.fields.iter().any(|f| tags(f).contains_key(tag(c))))
            .unwrap_or(self.options.codecs[0])
    }

    pub(super) fn unsupported(&self, p: &Package, st: &StructType) -> bool {
        let codec = self.codec(st);
        let mut names = BTreeSet::new();
        let mut visible = st.fields.is_empty();
        for field in &st.fields {
            let tags = tags(field);
            let mut options = tags
                .get(tag(codec))
                .map(String::as_str)
                .unwrap_or_default()
                .split(',');
            let rename = options.next().unwrap_or_default();
            if rename == "-" {
                visible = true;
                continue;
            }
            if matches!(field.typ, Expr::TypeFunction(_) | Expr::TypeChannel(_)) {
                continue;
            }
            visible |= field.name.is_empty()
                || field
                    .name
                    .iter()
                    .any(|n| n.name.starts_with(char::is_uppercase));
            if codec != "jsonv2" {
                continue;
            }
            let name = spelling(&field.typ);
            if name == "time.Duration"
                || options.clone().any(|opt| {
                    opt.starts_with("format:")
                        || opt == "omitEmpty"
                        || opt == "string" && name == "bool"
                })
            {
                return true;
            }
            if field.name.is_empty()
                && p.lookup(&name)
                    .is_some_and(|(_, s)| !matches!(s.typ, Expr::TypeStruct(_)))
            {
                return true;
            }
            for n in &field.name {
                if !n.name.starts_with(char::is_uppercase) && !rename.is_empty() {
                    return true;
                }
                if !names.insert(if rename.is_empty() {
                    n.name.clone()
                } else {
                    rename.to_owned()
                }) {
                    return true;
                }
            }
        }
        !visible
    }

    fn collect(
        &self,
        p: &'a Package,
        file: &'a File,
        st: &'a StructType,
        codec: &str,
        through_pointer: bool,
        plan: &mut Plan<'a>,
    ) -> Result<(), CliError> {
        if plan.active.iter().any(|&s| std::ptr::eq(st, s)) {
            return Ok(());
        }
        if plan.active.len() >= 96 {
            return Err(plain("excessively nested Go struct embedding"));
        }
        plan.active.push(st);
        let depth = plan.active.len();
        for field in &st.fields {
            let tags = tags(field);
            let mut parts = tags
                .get(tag(codec))
                .map(String::as_str)
                .unwrap_or_default()
                .split(',');
            let rename = parts.next().unwrap_or("");
            let options = parts.collect::<BTreeSet<_>>();
            if rename == "-" && options.is_empty() {
                continue;
            }
            let expr = &field.typ;
            let inner = pointer(expr).unwrap_or(expr);
            let anonymous = field.name.is_empty();
            let promote = rename.is_empty()
                && if codec == "yaml" {
                    options.contains("inline")
                } else {
                    anonymous || options.contains("embed")
                };
            let mut fallback = None;
            if promote {
                if let Some(name) = identifier(inner) {
                    let package = if let Expr::Selector(sel) = inner {
                        self.graph.resolve(file, &spelling(&sel.x))
                    } else {
                        Some(p)
                    };
                    if let Some(target) = package
                        && let Some((origin, spec)) = target.lookup(name)
                    {
                        match &spec.typ {
                            Expr::TypeStruct(nested) => {
                                let start = plan.fields.len();
                                self.collect(
                                    target,
                                    origin,
                                    nested,
                                    codec,
                                    through_pointer || pointer(expr).is_some(),
                                    plan,
                                )?;
                                if depth == 1
                                    && !through_pointer
                                    && pointer(expr).is_none()
                                    && !self.options.omitted(target, name)
                                    && self.encoding(target, name, 0).is_none()
                                    && start < plan.fields.len()
                                    && self.codec(nested) == codec
                                    && plan.fields[start..].iter().all(|c| c.fallback.is_none())
                                {
                                    plan.embedded.insert(
                                        start,
                                        Embedded {
                                            field,
                                            end: plan.fields.len(),
                                        },
                                    );
                                }
                                continue;
                            }
                            Expr::TypeMap(m)
                                if options.contains("inline") || options.contains("embed") =>
                            {
                                fallback = Some(&*m.val)
                            }
                            _ if spec.alias && anonymous => {
                                plan.embedded.insert(
                                    plan.fields.len(),
                                    Embedded {
                                        field,
                                        end: plan.fields.len() + 1,
                                    },
                                );
                            }
                            _ => {}
                        }
                    }
                }
                if let Expr::TypeMap(m) = inner {
                    fallback = Some(&*m.val);
                }
                if spelling(inner) == "jsontext.Value" {
                    fallback = Some(inner);
                }
            }
            let mut names = field
                .name
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>();
            if anonymous && let Some(n) = identifier(expr) {
                names.push(n);
            }
            for name in names {
                if !name.starts_with(char::is_uppercase) {
                    continue;
                }
                let key = if fallback.is_some() {
                    String::new()
                } else if rename.is_empty() {
                    name.to_owned()
                } else {
                    rename.to_owned()
                };
                plan.fields.push(Candidate {
                    p,
                    file,
                    field,
                    name,
                    key,
                    depth,
                    explicit: !rename.is_empty(),
                    through_pointer,
                    fallback,
                });
            }
        }
        plan.active.pop();
        Ok(())
    }

    fn fields(
        &mut self,
        p: &'a Package,
        file: &'a File,
        st: &'a StructType,
        depth: usize,
        through_pointer: bool,
    ) -> Result<Vec<String>, CliError> {
        let codec = self.codec(st);
        let mut plan = Plan::default();
        self.collect(p, file, st, codec, through_pointer, &mut plan)?;
        let selected = plan.winners();
        // A generated field called "int" shadows the universe name in
        // nested structs as well. Qualify the primitive only in this scope.
        let mut added = vec![];
        for name in selected.keys().copied() {
            if (is_numeric(name)
                || matches!(name, "bool" | "bytes" | "string" | "float" | "number"))
                && self.shadowed.insert(name.to_owned())
            {
                added.push(name);
            }
        }
        let file_of_struct = file;
        let mut rows = vec![];
        let mut skip = 0;
        for (i, c) in plan.fields.iter().enumerate() {
            if i < skip || selected.get(c.key.as_str()) != Some(&i) {
                continue;
            }
            if let Some(group) = plan.embedded.get(&i)
                && (i..group.end).all(|j| selected.get(plan.fields[j].key.as_str()) == Some(&j))
            {
                if let Some(reference) = self.ty(p, file, &group.field.typ, depth + 1)? {
                    if !rows.is_empty() {
                        rows.push(String::new());
                    }
                    let spread = if self.graph.explicit_open && reference.contains('#') {
                        "..."
                    } else {
                        ""
                    };
                    rows.push(format!(
                        "{}{reference}{spread}",
                        comments(&group.field.comments)
                    ));
                }
                skip = group.end;
                continue;
            }
            let (p, file, field, name, key) = (c.p, c.file, c.field, c.name, c.key.as_str());
            if let Some(fallback) = c.fallback {
                if spelling(fallback) == "jsontext.Value" {
                    rows.push("...".into());
                    continue;
                }
                if let Some(ty) = self.ty(p, file, fallback, depth + 1)? {
                    let mut labels = selected
                        .keys()
                        .filter(|k| !k.is_empty())
                        .map(|k| format!("!={}", schema::quoted(k)))
                        .collect::<Vec<_>>()
                        .join(" & ");
                    if labels.is_empty() {
                        labels.push_str("string");
                    }
                    rows.push(format!("[{labels}]: {ty}"));
                }
                continue;
            }
            let tags = tags(field);
            let options = tags
                .get(tag(codec))
                .map(String::as_str)
                .unwrap_or_default()
                .split(',')
                .skip(1)
                .collect::<BTreeSet<_>>();
            let expr = &field.typ;
            let is_pointer = pointer(expr).is_some();
            let inner = pointer(expr).unwrap_or(expr);
            let mut raw = spelling(expr);
            if spelling(inner) == "Time" && super::types::dot_time(file) {
                raw = raw.replace("Time", "time.Time");
            }
            if let Expr::Selector(s) = inner
                && is_pointer
                && let Some(pkg) = self.graph.resolve(file, &spelling(&s.x))
                && !std::ptr::eq(c.file, file_of_struct)
            {
                raw = format!("*{}.{}", pkg.path, s.sel.name);
            }
            if p.path != self.package.path && p.lookup(&raw).is_some() {
                raw = format!("{}.{raw}", p.name);
            }
            let doc = comments(&field.comments);
            let through_pointer = c.through_pointer;
            let omitempty = options.contains("omitempty")
                && !(codec == "jsonv2" && (is_numeric(&raw) || raw == "bool"));
            let mut optional = is_pointer
                || through_pointer
                || omitempty
                || options.contains("omitzero")
                || marker(&doc, "+optional");
            if marker(&doc, "+required") {
                optional = false;
            }
            let Some(mut value) = self.ty(p, file, expr, depth + 1)? else {
                continue;
            };
            let inner_name = spelling(inner);
            let named_primitive = p
                .lookup(&inner_name)
                .is_some_and(|(_, spec)| is_numeric(&spelling(&spec.typ)));
            if options.contains("string")
                && (is_numeric(&inner_name)
                    || named_primitive
                    || matches!(inner_name.as_str(), "bool" | "string"))
            {
                value = if is_pointer && !self.kubernetes {
                    "null | string"
                } else {
                    "string"
                }
                .into();
            }
            if codec == "toml" || marker(&doc, "+required") {
                value = value.trim_start_matches("null | ").to_owned();
            }
            if marker(&doc, "+nullable") && !value.starts_with("null | ") {
                value = format!("null | {value}");
            }
            let renamed = key != name;
            let changed = value.replace("_#", "").replace('#', "") != raw;
            if !matches!(inner, Expr::TypeStruct(_)) {
                for key in &self.shadowed {
                    if value.contains(key) {
                        let pattern = Regex::new(&format!(r"\b{key}\b")).unwrap();
                        value = pattern.replace_all(&value, format!("__{key}")).into_owned();
                    }
                }
            }
            if let Some(cue) = tags.get("cue")
                && constraint(cue)
            {
                value.push_str(" & ");
                value.push_str(cue);
            }
            let mut attrs = String::new();
            if renamed || changed {
                let key = if renamed { name } else { "" };
                let typ = if changed {
                    format!(",{}", attribute(&raw))
                } else {
                    String::new()
                };
                attrs.push_str(&format!(" @go({key}{typ})"));
            }
            for (tag, attr) in &tags {
                if matches!(
                    tag.as_str(),
                    "json" | "yaml" | "cue" | "protobuf_key" | "protobuf_val"
                ) || !tag.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                {
                    continue;
                }
                if tag == "protobuf" {
                    let mut parts = attr.split(',');
                    if let (Some(wire), Some(number)) = (parts.next(), parts.next()) {
                        let wire = if let (Some(k), Some(v)) =
                            (tags.get("protobuf_key"), tags.get("protobuf_val"))
                        {
                            format!(
                                "map[{}]{}",
                                k.split(',').next().unwrap_or(""),
                                v.split(',').next().unwrap_or("")
                            )
                        } else {
                            wire.to_owned()
                        };
                        let name = parts
                            .find(|s| s.starts_with("name="))
                            .map(|s| format!(",{s}"))
                            .unwrap_or_else(|| {
                                if attr.ends_with(',') {
                                    ",".into()
                                } else {
                                    String::new()
                                }
                            });
                        attrs.push_str(&format!(
                            " @protobuf({})",
                            attribute(&format!("{number},{wire}{name}"))
                        ));
                    }
                } else {
                    attrs.push_str(&format!(" @{tag}({})", attribute(attr)));
                }
            }
            if !doc.is_empty() {
                rows.push(String::new());
            }
            let mark = if optional { "?" } else { "" };
            rows.push(format!("{doc}{}{mark}: {value}{attrs}", schema::label(key)));
        }
        for name in added {
            self.shadowed.remove(name);
        }
        Ok(rows)
    }
}
