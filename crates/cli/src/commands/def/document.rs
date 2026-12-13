//! Preserve references and documentation that disappear when CUE is frozen
//! into a value. Consolidate only declarations belonging to the requested root.
use std::collections::HashMap;

use rscue_core::{Span, Spanned, VecDiagnosticSink};
use rscue_loader::module;
use rscue_parser::{
    AstArena, AstVisitor, BinaryOp, Decl, DeclId, Expr, ExprId, FieldConstraint, FieldId,
    FieldLabelKind, File, Selector, visit,
};

use super::super::rewrite;
use super::{CliError, DefArgs, Sources, ValueView, cue, formatted, plain};

struct Part<'a> {
    file: File,
    arena: AstArena,
    text: &'a str,
    external: HashMap<String, usize>,
}

impl<'a> Part<'a> {
    fn raw(&self, span: Span) -> &'a str {
        &self.text[span.start as usize..span.end as usize]
    }

    fn load(sources: &'a Sources, root: usize) -> Vec<Self> {
        let package = &sources.graph.packages[root];
        let mut files: Vec<_> = package.files.iter().collect();
        files.sort_by_key(|f| &f.path);
        files
            .into_iter()
            .map(|source| {
                let text = sources.text(source.file_id);
                let (file, arena) =
                    rscue_parser::parse_file(source.file_id, text, &mut VecDiagnosticSink::new());
                let mut external = HashMap::new();
                for &id in arena.import_decls(file.imports) {
                    for &spec in arena.import_specs(arena.import_decl(id).specs) {
                        let spec = arena.import_spec(spec);
                        let raw = rscue_parser::unquote_string(arena.str(spec.raw_path))
                            .unwrap_or_default();
                        let parsed = module::parse_import_path(&raw);
                        let name = spec.alias.map_or(parsed.qualifier, |n| arena.str(n.name));
                        if let Some(key) = package.resolved_import_map.get(&raw)
                            && let Some(&index) = sources.graph.by_key.get(key)
                        {
                            external.insert(name.to_owned(), index);
                        }
                    }
                }
                Part {
                    file,
                    arena,
                    text,
                    external,
                }
            })
            .collect()
    }

    fn field_key(&self, id: FieldId) -> Option<&str> {
        let field = self.arena.field(id);
        let [label] = self.arena.field_labels(field.labels) else {
            return None;
        };
        if label.constraint != FieldConstraint::None
            || label.prefix_alias.is_some()
            || label.postfix_alias.is_some()
        {
            return None;
        }
        match label.kind {
            FieldLabelKind::Ident(n) => Some(self.arena.str(n.name)),
            _ => None,
        }
    }

    fn decls(&self) -> &[DeclId] {
        self.arena.decl_list(self.file.decls)
    }

    fn field(&self, key: &str) -> Option<FieldId> {
        self.decls().iter().find_map(|&d| match self.arena.decl(d) {
            Decl::Field(id) if self.field_key(*id) == Some(key) => Some(*id),
            _ => None,
        })
    }

    fn declaration(&self, id: DeclId, include_doc: bool) -> String {
        let decl = self.arena.decl(id);
        let span = decl.resolve_span(&self.arena);
        let mut result = String::new();
        if include_doc {
            let doc = doc_before(self.text, span.start);
            if !doc.is_empty() {
                result.push_str(&doc);
                result.push('\n');
            }
        }
        match decl {
            Decl::Field(id) => {
                let field = self.arena.field(*id);
                let expr = self.arena.expr(field.value);
                let value_span = expr.span();
                result.push_str(&self.text[span.start as usize..value_span.start as usize]);
                result.push_str(&self.expression(field.value, field.attrs.is_empty()));
                result.push_str(&self.text[value_span.end as usize..span.end as usize]);
            }
            _ => result.push_str(self.raw(span)),
        }
        result
    }

    fn imports(&self) -> impl Iterator<Item = (String, &str)> {
        self.arena
            .import_decls(self.file.imports)
            .iter()
            .flat_map(|&id| self.arena.import_specs(self.arena.import_decl(id).specs))
            .map(|&id| {
                let spec = self.arena.import_spec(id);
                let raw =
                    rscue_parser::unquote_string(self.arena.str(spec.raw_path)).unwrap_or_default();
                let name = spec
                    .alias
                    .map_or(module::parse_import_path(&raw).qualifier, |a| {
                        self.arena.str(a.name)
                    });
                (name.to_owned(), self.raw(spec.span))
            })
    }

    fn is_reference(&self, id: ExprId) -> bool {
        match self.arena.expr(id) {
            Expr::Ident(name) => self.arena.str(name.name).starts_with('#'),
            Expr::Selector { .. } => true,
            Expr::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
                ..
            } => self.is_reference(*lhs) || self.is_reference(*rhs),
            _ => false,
        }
    }

    fn data_term(&self, id: ExprId) -> String {
        if let Expr::Struct(st) = self.arena.expr(id)
            && let [child] = self.arena.decl_list(st.decls)
        {
            return format!("{{{}}}", self.declaration(*child, false));
        }
        self.expression(id, false)
    }

    fn expression(&self, id: ExprId, shorthand: bool) -> String {
        let expr = self.arena.expr(id);
        if let Expr::Struct(st) = expr
            && !st.closed_hash
        {
            let children = self.arena.decl_list(st.decls);
            if children.is_empty() {
                return "{}".into();
            }
            if let [child] = children {
                let decl = self.arena.decl(*child);
                if shorthand
                    && matches!(decl, Decl::Field(_))
                    && doc_before(self.text, decl.resolve_span(&self.arena).start).is_empty()
                {
                    return self.declaration(*child, false);
                }
                if !self.raw(st.span).contains('\n') {
                    return format!("{{{}}}", self.declaration(*child, false));
                }
            }
            let body = children
                .iter()
                .map(|&child| self.declaration(child, true))
                .collect::<Vec<_>>()
                .join("\n");
            return format!("{{\n{body}\n}}");
        }
        if let Expr::Binary {
            op: BinaryOp::And,
            lhs,
            rhs,
            ..
        } = expr
        {
            let left = self.arena.expr(*lhs);
            let right = self.arena.expr(*rhs);
            if matches!(left,Expr::Ident(n) if self.arena.str(n.name).starts_with('#'))
                && matches!(
                    right,
                    Expr::Int(_)
                        | Expr::Float(_)
                        | Expr::Bool { .. }
                        | Expr::String(_)
                        | Expr::Bytes(_)
                        | Expr::Null(_)
                )
            {
                return format!("{} & {{{}}}", self.raw(left.span()), self.raw(right.span()));
            }
        }
        self.raw(expr.span()).to_owned()
    }
}

#[derive(Default)]
struct Header {
    before: Vec<String>,
    docs: Vec<String>,
    after: Vec<String>,
    trailing: String,
    imports: Vec<String>,
}

impl Header {
    fn add(&mut self, part: &Part<'_>, inline: bool) {
        let first = part
            .decls()
            .first()
            .map(|&d| part.arena.decl(d).resolve_span(&part.arena).start)
            .unwrap_or(part.text.len() as u32);
        let first_import = part
            .arena
            .import_decls(part.file.imports)
            .first()
            .map(|&id| part.arena.import_decl(id).span.start);
        let first_item = first_import.unwrap_or(first);
        let start = part.file.package.map_or(first_item, |p| p.span.start);
        let prefix = &part.text[..start as usize];
        let mut groups = comment_groups(prefix);
        if part.file.package.is_none() && !doc_before(part.text, first_item).is_empty() {
            groups.pop();
        }
        if !groups.is_empty() {
            let index = if part.file.package.is_some() {
                groups.len() - 1
            } else {
                0
            };
            self.docs.push(groups.remove(index));
            self.before.extend(groups);
        }
        if let Some(pkg) = part.file.package {
            let rest = &part.text[pkg.span.end as usize..first_item as usize];
            if let Some((trailing, between)) = rest.split_once('\n') {
                if trailing.trim().starts_with("//") && self.trailing.is_empty() {
                    self.trailing = format!(" {}", trailing.trim());
                }
                let mut extra = comment_groups(between);
                if !doc_before(part.text, first_item).is_empty() {
                    extra.pop();
                }
                self.after.extend(extra);
            }
        }
        for (name, line) in part.imports() {
            if inline && part.external.contains_key(&name) {
                continue;
            }
            if !self.imports.iter().any(|old| old == line) {
                self.imports.push(line.to_owned());
            }
        }
    }

    fn write(mut self, package: Option<&str>) -> String {
        let docs = self.docs.join("\n//\n");
        if let Some(p) = package {
            let mut line = format!("package {p}{}", self.trailing);
            if !docs.is_empty() {
                line = format!("{docs}\n{line}");
            }
            self.before.push(line);
        } else if !docs.is_empty() {
            self.before.insert(0, docs);
        }
        self.before.extend(self.after);
        match &self.imports[..] {
            [] => {}
            [single] => self.before.push(format!("import {single}")),
            many => self
                .before
                .push(format!("import (\n{}\n)", many.join("\n"))),
        }
        let mut text = self.before.join("\n\n");
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text
    }
}

fn comment_groups(text: &str) -> Vec<String> {
    let mut groups = Vec::new();
    let mut current = Vec::new();
    for line in text.lines().chain([""]) {
        if line.trim().starts_with("//") {
            current.push(line.trim());
        } else if !current.is_empty() {
            groups.push(current.join("\n"));
            current.clear();
        }
    }
    groups
}

fn doc_before(text: &str, start: u32) -> String {
    rscue_core::FieldDoc::before(text, start)
        .map(|doc| doc.text)
        .unwrap_or_default()
}

struct Entry {
    documentation: Vec<String>,
    declaration: String,
    named_constraint: bool,
}

/// A data input is an additional conjunct on the schema. For named
/// constraints retain its declaration instead of emitting an expanded
/// copy of the imported type with the data already substituted.
pub(super) fn with_data(
    sources: &Sources,
    root: usize,
    data_count: usize,
    selector: Option<&str>,
    value: &dyn ValueView,
    args: &DefArgs,
) -> Result<Option<String>, CliError> {
    let data = &sources.graph.packages[root].files[..data_count];
    let positions: HashMap<_, _> = data
        .iter()
        .enumerate()
        .map(|(i, f)| (f.file_id, i + 1))
        .collect();
    let mut parts = Part::load(sources, root);
    parts.sort_by_key(|p| positions.get(&p.file.file_id).copied().unwrap_or_default());
    let schema_count = parts.len() - data.len();
    let (schema, inputs) = parts.split_at(schema_count);
    // The normal data encoder has the evaluated embed contents. Reprinting
    // a directive here would introduce an unresolved file dependency.
    if schema.iter().any(|p| p.text.contains("@embed(")) {
        return Ok(None);
    }
    if let Some(name) = selector {
        // Only reconstruct a selection when we can account for every
        // contribution. An embedding or a repeated declaration can further
        // constrain this field, so preserve the evaluated value in that case.
        let mut selected = None;
        for part in schema {
            for &id in part.decls() {
                let Decl::Field(field) = part.arena.decl(id) else {
                    return Ok(None);
                };
                let Some(key) = part.field_key(*field) else {
                    return Ok(None);
                };
                if key == name {
                    let field = part.arena.field(*field);
                    if selected.is_some() || !field.attrs.is_empty() {
                        return Ok(None);
                    }
                    selected = Some((part, field));
                }
            }
        }
        let Some((part, field)) = selected else {
            return Ok(None);
        };
        let Expr::Selector { base, .. } = part.arena.expr(field.value) else {
            return Ok(None);
        };
        let Expr::Ident(alias) = part.arena.expr(*base) else {
            return Ok(None);
        };
        let qualifier = part.arena.str(alias.name);
        let Some((_, spec)) = part.imports().find(|(name, _)| name == qualifier) else {
            return Ok(None);
        };
        let mut header = Header::default();
        header.imports.push(spec.to_owned());
        let mut text = header.write(args.data.package.as_deref());
        if value.struct_is_closed() {
            text.push_str("_#def\n_#def: ");
        }
        text.push_str(&part.expression(field.value, false));
        for input in inputs {
            if let Some(id) = input.field(name) {
                text.push_str(" & ");
                text.push_str(&input.data_term(input.arena.field(id).value));
            }
        }
        return formatted(&text).map(Some);
    }
    let named = schema.iter().any(|p| {
        p.decls().iter().any(|&id| match p.arena.decl(id) {
            Decl::Field(f) => p.is_reference(p.arena.field(*f).value),
            _ => false,
        })
    });
    if !named {
        return Ok(None);
    }
    consolidate_parts(sources, root, None, value, args, &parts, schema_count).map(Some)
}

pub(super) fn consolidate(
    sources: &Sources,
    root: usize,
    selector: Option<&str>,
    value: &dyn ValueView,
    args: &DefArgs,
) -> Result<String, CliError> {
    let parts = Part::load(sources, root);
    consolidate_parts(sources, root, selector, value, args, &parts, parts.len())
}

fn consolidate_parts(
    sources: &Sources,
    root: usize,
    selector: Option<&str>,
    value: &dyn ValueView,
    args: &DefArgs,
    parts: &[Part<'_>],
    schema_count: usize,
) -> Result<String, CliError> {
    let override_package = args.data.package.as_deref();
    if let Some(path) = selector {
        let mut text = Header::default().write(override_package);
        let mut selected = cue(value, false)?;
        let source_field = parts.iter().find_map(|p| p.field(path).map(|f| (p, f)));
        if let Some((part, field)) = source_field
            && let id = part.arena.field(field).value
            && matches!(part.arena.expr(id), Expr::Struct(_))
        {
            let body = part.expression(id, path.starts_with('#'));
            if path.starts_with('#') {
                selected = format!("_#def\n_#def: {body}");
            } else {
                selected = body
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                    .unwrap_or(&body)
                    .trim()
                    .to_owned();
            }
        } else if let Some((part, field)) = source_field {
            let id = part.arena.field(field).value;
            if let Expr::Binary {
                op: BinaryOp::And,
                lhs,
                ..
            } = part.arena.expr(id)
                && let Expr::Ident(n) = part.arena.expr(*lhs)
                && let key = part.arena.str(n.name)
                && key.starts_with('#')
                && let Some((other, def)) = parts.iter().find_map(|p| p.field(key).map(|d| (p, d)))
            {
                let base = other.expression(other.arena.field(def).value, false);
                let expanded = part.expression(id, false);
                if let Some(tail) = expanded.strip_prefix(key) {
                    selected = if value.struct_is_closed() {
                        format!("_#def\n_#def: {base}{tail}")
                    } else {
                        format!("{base}{tail}")
                    };
                }
            }
        }
        text.push_str(&selected);
        return formatted(&text);
    }
    let package = override_package.or_else(|| {
        if schema_count == parts.len() {
            sources.graph.packages[root].package_name.as_deref()
        } else {
            None
        }
    });
    let mut header = Header::default();
    let mut fields = HashMap::<String, usize>::new();
    let mut body = Vec::<Entry>::new();
    for (index, part) in parts.iter().enumerate() {
        let data = index >= schema_count;
        if !data {
            header.add(part, args.inline_imports);
        }
        for &id in part.decls() {
            let decl = part.arena.decl(id);
            let mut doc = doc_before(part.text, decl.resolve_span(&part.arena).start);
            let mut declaration = part.declaration(id, false);
            let mut named_constraint = false;
            if !doc.is_empty()
                && let Decl::Field(fid) = decl
                && let [first, .., last] = part.arena.field_labels(part.arena.field(*fid).labels)
                && first.span != last.span
                && let Some((label, rest)) = declaration.split_once(':')
            {
                declaration = format!("{label}: {{\n{doc}\n{rest}\n}}");
                doc.clear();
            }
            if args.inline_imports && !part.external.is_empty() {
                declaration = inline(sources, part, &declaration)?;
            }
            if let Decl::Field(fid) = decl
                && let Some(name) = part.field_key(*fid)
            {
                let field = part.arena.field(*fid);
                let init = part.arena.expr(field.value);
                let injected = !args.inject.is_empty() || args.inject_vars;
                named_constraint = !data
                    && schema_count < parts.len()
                    && field.attrs.is_empty()
                    && part.is_reference(field.value);
                if let Some(&index) = fields.get(name) {
                    let old = &mut body[index];
                    if !data
                        && old.declaration != declaration
                        && (named_constraint || old.named_constraint)
                    {
                        // Keep separate schema conjuncts. Appending to the raw
                        // declaration would change disjunction precedence.
                        if named_constraint {
                            fields.insert(name.to_owned(), body.len());
                        }
                        body.push(Entry {
                            documentation: if doc.is_empty() { vec![] } else { vec![doc] },
                            declaration,
                            named_constraint,
                        });
                        continue;
                    }
                    if !doc.is_empty() {
                        old.documentation.push(doc.clone());
                    }
                    if old.declaration == declaration {
                        continue;
                    }
                    if data && old.named_constraint && field.attrs.is_empty() {
                        old.declaration.push_str(" & ");
                        old.declaration.push_str(&part.data_term(field.value));
                        continue;
                    }
                    if let Some(unified) = value.lookup_field(name) {
                        old.declaration = format!("{name}: {}", cue(unified, true)?.trim());
                        continue;
                    }
                } else {
                    fields.insert(name.to_owned(), body.len());
                }
                if (injected && !field.attrs.is_empty()
                    || matches!(init,Expr::Binary {lhs,rhs,..}
                    if matches!(part.arena.expr(*lhs), Expr::Int(_)|Expr::Float(_))
                    && matches!(part.arena.expr(*rhs), Expr::Int(_)|Expr::Float(_))))
                    && let Some(v) = value.lookup_field(name)
                {
                    let attrs = &part.text[init.span().end as usize..field.span.end as usize];
                    declaration = format!("{name}: {}{attrs}", cue(v, true)?.trim());
                }
            }
            body.push(Entry {
                documentation: if doc.is_empty() { vec![] } else { vec![doc] },
                declaration,
                named_constraint,
            });
        }
    }
    let mut text = header.write(package);
    for (i, entry) in body.into_iter().enumerate() {
        if !entry.documentation.is_empty() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&entry.documentation.join("\n//\n"));
            text.push('\n');
        }
        text.push_str(&entry.declaration);
        text.push('\n');
    }
    formatted(&text)
}

fn inline(sources: &Sources, part: &Part<'_>, text: &str) -> Result<String, CliError> {
    let mut diags = VecDiagnosticSink::new();
    let (file, arena) = rscue_parser::parse_file(part.file.file_id, text, &mut diags);
    let mut visitor = Imported {
        imports: &part.external,
        references: vec![],
    };
    visitor.visit_file(&arena, &file);
    let mut edits = vec![];
    for (span, root, path) in visitor.references {
        let parts = Part::load(sources, root);
        let Some((p, f, count)) = parts.iter().find_map(|p| {
            p.decls().iter().find_map(|&d| {
                let Decl::Field(f) = p.arena.decl(d) else {
                    return None;
                };
                let labels = p.arena.field_labels(p.arena.field(*f).labels);
                (labels.len()<=path.len() && labels.iter().zip(&path).all(|(l,key)|
                    matches!(l.kind,FieldLabelKind::Ident(name) if p.arena.str(name.name)==key)
                )).then_some((p,*f,labels.len()))
            })
        }) else {
            return Err(plain(format!("cannot inline imported field {:?}", path[0])));
        };
        let mut expr = p.arena.field(f).value;
        let mut pending = &path[count..];
        while let Some((next, tail)) = pending.split_first() {
            let Expr::Struct(st) = p.arena.expr(expr) else {
                break;
            };
            let Some(value) =
                p.arena
                    .decl_list(st.decls)
                    .iter()
                    .find_map(|&d| match p.arena.decl(d) {
                        Decl::Field(fid) if p.field_key(*fid) == Some(next) => {
                            Some(p.arena.field(*fid).value)
                        }
                        _ => None,
                    })
            else {
                break;
            };
            expr = value;
            pending = tail;
        }
        let mut replacement = if let Expr::Ident(n) = p.arena.expr(expr)
            && let Some(inner) = p.field(p.arena.str(n.name))
        {
            p.expression(p.arena.field(inner).value, false)
        } else {
            p.expression(expr, false)
        };
        for component in pending {
            replacement.push('.');
            replacement.push_str(component);
        }
        edits.push((span, replacement));
    }
    rewrite::apply(text, edits)
}

struct Imported<'a> {
    imports: &'a HashMap<String, usize>,
    references: Vec<(Span, usize, Vec<String>)>,
}

impl AstVisitor for Imported<'_> {
    fn visit_expr(&mut self, arena: &AstArena, id: ExprId) {
        let mut node = arena.expr(id);
        let mut labels = Vec::new();
        while let Expr::Selector {
            base,
            sel: Selector::Ident(n),
            ..
        } = node
        {
            labels.push(arena.str(n.name).to_owned());
            node = arena.expr(*base);
        }
        if !labels.is_empty()
            && let Expr::Ident(n) = node
            && let Some(&root) = self.imports.get(arena.str(n.name))
        {
            labels.reverse();
            self.references.push((arena.expr(id).span(), root, labels));
            return;
        }
        visit::walk_expr(self, arena, id);
    }
}
