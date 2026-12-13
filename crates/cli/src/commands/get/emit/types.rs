use super::{
    CliError, Emitter, Expr, File, Package, definition, is_numeric, plain, schema, unquote,
};
use gosyn::token::Operator;

pub(super) fn identifier(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Ident(id) => Some(&id.name),
        Expr::Selector(sel) => Some(&sel.sel.name),
        Expr::TypePointer(p) => identifier(&p.typ),
        Expr::Star(p) => identifier(&p.right),
        Expr::Paren(p) => identifier(&p.expr),
        Expr::Index(i) => identifier(&i.left),
        Expr::IndexList(i) => identifier(&i.left),
        _ => None,
    }
}

pub(super) fn dot_time(file: &File) -> bool {
    file.imports
        .iter()
        .any(|i| i.name.as_ref().is_some_and(|n| n.name == ".") && unquote(&i.path.value) == "time")
}

pub(super) fn pointer(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Star(p) => Some(&p.right),
        Expr::TypePointer(p) => Some(&p.typ),
        _ => None,
    }
}

pub(super) fn spelling(expr: &Expr) -> String {
    if let Some(ptr) = pointer(expr) {
        return format!("*{}", spelling(ptr));
    }
    match expr {
        Expr::Ident(id) => id.name.clone(),
        Expr::Selector(sel) => format!("{}.{}", spelling(&sel.x), sel.sel.name),
        Expr::Paren(p) => spelling(&p.expr),
        Expr::BasicLit(lit) => lit.value.clone(),
        Expr::TypeSlice(s) => format!("[]{}", spelling(&s.typ)),
        Expr::TypeArray(s) => format!("[{}]{}", spelling(&s.len), spelling(&s.typ)),
        Expr::TypeMap(m) => format!("map[{}]{}", spelling(&m.key), spelling(&m.val)),
        Expr::TypeInterface(i) => format!(
            "interface{{{}}}",
            i.methods
                .list
                .iter()
                .filter_map(|m| m.name.first())
                .map(|n| format!("{}()", n.name))
                .collect::<Vec<_>>()
                .join("; ")
        ),
        Expr::TypeStruct(s) => format!(
            "struct{{{}}}",
            s.fields
                .iter()
                .map(|f| {
                    let mut field = f
                        .name
                        .iter()
                        .map(|n| n.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if !field.is_empty() {
                        field.push(' ');
                    }
                    field.push_str(&spelling(&f.typ));
                    if let Some(tag) = &f.tag {
                        field.push(' ');
                        field.push_str(&schema::quoted(&unquote(&tag.value)));
                    }
                    field
                })
                .collect::<Vec<_>>()
                .join("; ")
        ),
        Expr::Index(s) => format!("{}[{}]", spelling(&s.left), spelling(&s.index)),
        Expr::IndexList(s) => format!(
            "{}[{}]",
            spelling(&s.left),
            s.indices
                .iter()
                .map(spelling)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => "_".to_owned(),
    }
}

impl<'a> Emitter<'a> {
    pub(super) fn encoding(&self, p: &Package, name: &str, depth: usize) -> Option<&'static str> {
        if depth > 20 {
            return None;
        }
        let mut text = false;
        for method in p.methods(name) {
            if self.options.skip_method(p, name, method) {
                continue;
            }
            match method {
                "MarshalJSON" | "UnmarshalJSON" | "MarshalYAML" | "UnmarshalYAML"
                | "MarshalJSONTo" | "UnmarshalJSONFrom" => return Some("_"),
                "MarshalText" | "UnmarshalText" => text = true,
                _ => {}
            }
        }
        if text {
            return Some("string");
        }
        let (_, spec) = p.lookup(name)?;
        if spec.alias
            && let Expr::Ident(id) = &spec.typ
        {
            return self.encoding(p, &id.name, depth + 1);
        }
        let mut promoted = None;
        if let Expr::TypeStruct(st) = &spec.typ {
            for field in &st.fields {
                if field.name.is_empty()
                    && let Some(n) = identifier(&field.typ)
                    && n != name
                    && let Some(codec) = self.encoding(p, n, depth + 1)
                {
                    let method = if codec == "string" {
                        "MarshalText"
                    } else {
                        "MarshalJSON"
                    };
                    if !self.options.skip_method(p, name, method) {
                        if promoted.is_some() {
                            return None;
                        }
                        promoted = Some(codec);
                    }
                }
            }
        }
        promoted
    }

    pub(super) fn ty(
        &mut self,
        p: &'a Package,
        file: &'a File,
        expr: &'a Expr,
        depth: usize,
    ) -> Result<Option<String>, CliError> {
        if depth >= 96 {
            return Err(plain("excessively nested or cyclic Go type alias"));
        }
        if let Some(inner) = pointer(expr) {
            let Some(val) = self.ty(p, file, inner, depth + 1)? else {
                return Ok(None);
            };
            return Ok(Some(
                if self.kubernetes || self.options.codecs[0] == "toml" {
                    val
                } else {
                    format!("null | {val}")
                },
            ));
        }
        let result = match expr {
            Expr::Ident(id) => {
                let name = id.name.as_str();
                if let Some(param) = self.parameters.get(name) {
                    return Ok(Some(param.clone()));
                }
                match name {
                    "Time" if dot_time(file) => {
                        self.imports.insert("time".into(), "\"time\"".into());
                        "time.Time".into()
                    }
                    "string" | "bool" => name.into(),
                    "byte" => "uint8".into(),
                    "rune" => "int32".into(),
                    "uintptr" => "uint64".into(),
                    "any" | "comparable" | "error" | "complex64" | "complex128" => "_".into(),
                    _ if is_numeric(name) => name.into(),
                    _ => return self.reference(p, file, p, name, None, depth),
                }
            }
            Expr::Selector(s) => {
                let prefix = spelling(&s.x);
                let name = &s.sel.name;
                if let Some(pkg) = self.graph.resolve(file, &prefix) {
                    if pkg.path == "cuelang.org/go/cue" && name == "Value" {
                        return Ok(Some("_".into()));
                    }
                    return self.reference(p, file, pkg, name, Some(&prefix), depth);
                }
                let path = file
                    .imports
                    .iter()
                    .find_map(|i| {
                        let path = unquote(&i.path.value);
                        let alias = i
                            .name
                            .as_ref()
                            .map(|n| n.name.as_str())
                            .or_else(|| path.rsplit('/').next())?;
                        (alias == prefix).then_some(path)
                    })
                    .unwrap_or(prefix.clone());
                match (path.as_str(), name.as_str()) {
                    ("time", "Time") => {
                        self.imports.insert(
                            path,
                            format!(
                                "{}\"time\"",
                                if prefix == "time" {
                                    String::new()
                                } else {
                                    format!("{prefix} ")
                                }
                            ),
                        );
                        format!("{prefix}.Time")
                    }
                    ("reflect", "Value") => return Ok(None),
                    ("time", "Duration") => "int".into(),
                    ("unsafe", "Pointer") => "uint64".into(),
                    ("math/big", "Int") => "int".into(),
                    ("math/big", "Float" | "Rat") => "string".into(),
                    ("encoding", "TextMarshaler" | "TextUnmarshaler") | ("net", "IP" | "URL") => {
                        "string".into()
                    }
                    _ => "_".into(),
                }
            }
            Expr::TypeStruct(st) => return self.structure(p, file, st, false, depth + 1),
            Expr::TypeInterface(interface) => {
                let mut constraints = vec![];
                for field in &interface.methods.list {
                    if !field.name.is_empty() {
                        continue;
                    }
                    if let Some(ty) = self.ty(p, file, &field.typ, depth + 1)? {
                        constraints.push(ty);
                    }
                }
                if constraints.is_empty() {
                    "_".into()
                } else {
                    constraints.join(" & ")
                }
            }
            Expr::TypeMap(m) => {
                if matches!(
                    spelling(&m.key).as_str(),
                    "bool" | "complex64" | "complex128"
                ) || pointer(&m.key).is_some()
                {
                    return Ok(None);
                }
                let Some(value) = self.ty(p, file, &m.val, depth + 1)? else {
                    return Ok(None);
                };
                format!("{{[string]: {value}}}")
            }
            Expr::TypeSlice(_) | Expr::TypeArray(_) => {
                let (length, child) = match expr {
                    Expr::TypeSlice(s) => (None, &*s.typ),
                    Expr::TypeArray(a) => (Some(spelling(&a.len)), &*a.typ),
                    _ => unreachable!(),
                };
                if matches!(spelling(child).as_str(), "byte" | "uint8") {
                    "bytes".into()
                } else {
                    let Some(element) =
                        self.ty(p, file, pointer(child).unwrap_or(child), depth + 1)?
                    else {
                        return Ok(None);
                    };
                    match length {
                        Some(n) => format!("{n} * [{element}]"),
                        None => format!("[...{element}]"),
                    }
                }
            }
            Expr::Operation(op) if op.op == Operator::Or => {
                let left = self
                    .ty(p, file, &op.x, depth + 1)?
                    .unwrap_or_else(|| "_".into());
                let Some(right) = &op.y else {
                    return Ok(None);
                };
                let right = self
                    .ty(p, file, right, depth + 1)?
                    .unwrap_or_else(|| "_".into());
                format!("{left} | {right}")
            }
            Expr::Operation(op) if op.op == Operator::Tiled => {
                return self.ty(p, file, &op.x, depth + 1);
            }
            Expr::Paren(x) => return self.ty(p, file, &x.expr, depth + 1),
            Expr::Index(x) => return self.ty(p, file, &x.left, depth + 1),
            Expr::IndexList(x) => return self.ty(p, file, &x.left, depth + 1),
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    fn reference(
        &mut self,
        from: &Package,
        _file: &File,
        target: &'a Package,
        name: &str,
        prefix: Option<&str>,
        depth: usize,
    ) -> Result<Option<String>, CliError> {
        if self.options.omitted(target, name) {
            return Ok(Some("_".into()));
        }
        let Some((decl, spec)) = target.lookup(name) else {
            return Err(plain(format!("{}: undefined: {name}", target.path)));
        };
        if spec.alias {
            return self.ty(target, decl, &spec.typ, depth + 1);
        }
        if let Expr::TypeStruct(st) = &spec.typ
            && self.unsupported(target, st)
            && self.encoding(target, name, 0).is_none()
        {
            return Ok(None);
        }
        if target.path != self.package.path && !name.starts_with(char::is_uppercase) {
            return Ok(Some("_".into()));
        }
        let value = definition(name);
        if target.path == self.package.path {
            return Ok(Some(value));
        }
        let mut path = target.path.clone();
        if path.rsplit('/').next() != Some(target.name.as_str()) {
            path.push(':');
            path.push_str(&target.name);
        }
        let alias = self.imports.entry(path.clone()).or_insert_with(|| {
            let alias = prefix
                .filter(|_| from.path == self.package.path)
                .unwrap_or(&target.name);
            let quoted = schema::quoted(&path);
            if alias == target.name {
                quoted
            } else {
                format!("{alias} {quoted}")
            }
        });
        let prefix = alias
            .split_once(' ')
            .map_or(target.name.as_str(), |(n, _)| n);
        Ok(Some(format!("{prefix}.{value}")))
    }
}
