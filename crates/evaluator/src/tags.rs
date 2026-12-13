//! Validate injection sites before selection and resolve command-line bindings
//! once per loaded program. All roots and rows see the same tag variables.
use std::sync::Arc;

use rscue_core::{
    BottomKind, CueNumber, Diagnostic, DiagnosticSink, FileId, Span, parse_cue_float,
    parse_cue_number,
};
use rscue_loader::{
    BuildAttr, BuildExpr, ExcludeReason, LoadResult, is_valid_cue_package_ident, parse_build_expr,
};
use rscue_parser::ast::{
    AstArena, Attr, Comprehension, FieldConstraint, FieldId, FieldLabelKind, File, ListLit,
};
use rscue_parser::{AstVisitor, visit};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::attributes::{split_attribute_arguments, unquote_attribute_value};
use crate::graph::VertexValue;
use crate::{EvalError, TagBinding};
use smallvec::SmallVec;

type Injections = SmallVec<[Arc<VertexValue>; 1]>;
pub(crate) type Bindings = FxHashMap<Span, Injections>;

pub(crate) fn prepare(
    tags: &[TagBinding],
    inject_vars: bool,
    loaded: &LoadResult,
    parsed: &FxHashMap<FileId, (File, AstArena)>,
    diagnostics: &mut impl DiagnosticSink,
) -> Result<Bindings, EvalError> {
    if tags.is_empty() && parsed.values().all(|(_, arena)| arena.attrs().is_empty()) {
        return Ok(Bindings::default());
    }
    let mut sites = Sites::default();
    let mut seen = FxHashSet::default();
    for package in &loaded.packages {
        if package.module_version.is_some() {
            continue;
        }
        if !tags.is_empty() {
            // @if(!prod) uses prod even when that file was excluded.
            for ignored in &package.ignored_files {
                if let ExcludeReason::BuildTagMismatch { expr } = &ignored.reason {
                    collect(parse_build_expr(&ignored.path, expr)?, &mut sites.flags);
                }
            }
        }
        for file in &package.files {
            if !seen.insert(file.file_id) {
                continue;
            }
            if !tags.is_empty()
                && let Some(BuildAttr::If { expr_src, .. }) = &file.header.build_attr
            {
                collect(parse_build_expr(&file.path, expr_src)?, &mut sites.flags);
            }
            if let Some((source, arena)) = parsed.get(&file.file_id)
                && arena.attrs().iter().any(|a| arena.str(a.name) == "tag")
            {
                sites.visit_file(arena, source);
            }
        }
    }
    let result = sites.bind(tags, inject_vars);
    if sites.errors.is_empty() {
        return result;
    }
    if let Err(EvalError::InvalidTag { reason, .. }) = result {
        diagnostics.emit(Diagnostic::error(Span::dummy(), reason));
    }
    sites
        .errors
        .sort_by_key(|d| d.primary_span().map(|s| (s.file, s.start)));
    for error in sites.errors {
        diagnostics.emit(error);
    }
    Ok(Bindings::default())
}

#[derive(Default)]
struct Sites {
    fields: Vec<(Span, TagSpec)>,
    flags: FxHashSet<String>,
    errors: Vec<Diagnostic>,
    disallowed: Option<&'static str>,
}

impl Sites {
    fn bind(&self, tags: &[TagBinding], inject_vars: bool) -> Result<Bindings, EvalError> {
        if tags.is_empty() && !inject_vars {
            return Ok(Bindings::default());
        }
        for tag in tags {
            let (name, reason) = match tag {
                TagBinding::KeyValue { key, .. }
                    if !self.fields.iter().any(|(_, t)| t.name == *key) =>
                {
                    (key, format!("no tag for {key:?}"))
                }
                TagBinding::Flag { key }
                    if !self.flags.contains(key)
                        && !self.fields.iter().any(|(_, t)| t.matches_flag(key)) =>
                {
                    (key, format!("tag {key:?} not used in any file"))
                }
                _ => continue,
            };
            return Err(EvalError::InvalidTag {
                raw: name.clone(),
                reason,
            });
        }
        let mut vars = Variables::default();
        let mut values = Bindings::default();
        for (span, spec) in &self.fields {
            let value = spec.resolve(tags, inject_vars, &mut vars)?;
            if !value.is_empty() {
                values.insert(*span, value);
            }
        }
        Ok(values)
    }

    fn record(&mut self, arena: &AstArena, attr: &Attr) {
        if arena.str(attr.name) != "tag" {
            return;
        }
        if let Some(reason) = self.disallowed {
            self.errors.push(Diagnostic::error(attr.span, reason));
            return;
        }
        match TagSpec::parse(arena.str(attr.body)) {
            Ok(spec) => self.fields.push((attr.span, spec)),
            Err(message) => self.errors.push(Diagnostic::error(attr.span, message)),
        }
    }
}

impl AstVisitor for Sites {
    fn visit_list(&mut self, arena: &AstArena, list: &ListLit) {
        let outer = self.disallowed;
        self.disallowed
            .get_or_insert("@tag not allowed within lists");
        visit::walk_list(self, arena, list);
        self.disallowed = outer;
    }

    fn visit_comprehension(&mut self, arena: &AstArena, comp: &Comprehension) {
        let outer = self.disallowed;
        self.disallowed
            .get_or_insert("@tag not allowed within comprehension");
        visit::walk_comprehension(self, arena, comp);
        self.disallowed = outer;
    }

    fn visit_field(&mut self, arena: &AstArena, id: FieldId) {
        let field = arena.field(id);
        let outer = self.disallowed;
        if arena.field_labels(field.labels).iter().any(|label| {
            label.constraint != FieldConstraint::None
                || !matches!(
                    label.kind,
                    FieldLabelKind::Ident(_) | FieldLabelKind::String(_)
                )
        }) {
            self.disallowed
                .get_or_insert("@tag not allowed within field constraint");
        }
        for &attr in arena.attr_list(field.attrs) {
            self.record(arena, arena.attr(attr));
        }
        visit::walk_field(self, arena, id);
        self.disallowed = outer;
    }
}

struct TagSpec {
    name: String,
    ty: String,
    short: Vec<String>,
    variable: Option<String>,
}

impl TagSpec {
    fn parse(body: &str) -> Result<Self, String> {
        let args = split_attribute_arguments(body);
        let mut args = args.into_iter().map(str::trim);
        let name = unquote_attribute_value(args.next().unwrap_or_default());
        let ident = name.strip_prefix("_#").or_else(|| name.strip_prefix('#'));
        if !ident.map_or_else(
            || is_valid_cue_package_ident(&name),
            |rest| rest.is_empty() || is_valid_cue_package_ident(rest),
        ) {
            return Err(format!("invalid identifier {name:?}"));
        }
        let mut tag = Self {
            name,
            ty: "string".to_owned(),
            short: Vec::new(),
            variable: None,
        };
        for option in args {
            let Some((key, raw)) = option.split_once('=') else {
                continue;
            };
            let value = unquote_attribute_value(raw.trim());
            match key.trim() {
                "type" => {
                    // Preserve the existing float extension for callers.
                    if !matches!(
                        value.as_str(),
                        "int" | "number" | "bool" | "string" | "float"
                    ) {
                        return Err(format!("invalid type {value:?}"));
                    }
                    tag.ty = value;
                }
                "short" => {
                    for short in value.split('|').map(str::trim) {
                        if short.is_empty() || short.contains('=') {
                            return Err(format!("invalid shorthand {short:?}"));
                        }
                        tag.short.push(short.to_owned());
                    }
                }
                "var" if !value.is_empty() => tag.variable = Some(value),
                _ => {}
            }
        }
        Ok(tag)
    }

    fn matches_flag(&self, key: &str) -> bool {
        (self.ty == "bool" && self.name == key) || self.short.iter().any(|s| s == key)
    }

    fn resolve(
        &self,
        tags: &[TagBinding],
        inject_vars: bool,
        vars: &mut Variables,
    ) -> Result<Injections, EvalError> {
        let mut values = Injections::new();
        for tag in tags {
            let raw = match tag {
                TagBinding::KeyValue { key, value } if *key == self.name => value.as_str(),
                TagBinding::Flag { key } if key == &self.name && self.ty == "bool" => "true",
                TagBinding::Flag { key } if self.matches_flag(key) => key,
                _ => continue,
            };
            values.push(Arc::new(self.parse_value(raw)?));
        }
        if values.is_empty()
            && inject_vars
            && let Some(var) = &self.variable
        {
            values.push(vars.get(var)?);
        }
        Ok(values)
    }

    fn parse_value(&self, raw: &str) -> Result<VertexValue, EvalError> {
        let name = &self.name;
        let invalid = |reason| EvalError::InvalidTag {
            raw: name.clone(),
            reason,
        };
        match self.ty.as_str() {
            "bool" => match raw.trim() {
                "true" | "TRUE" | "True" | "t" | "T" | "1" => Ok(VertexValue::Bool(Some(true))),
                "false" | "FALSE" | "False" | "f" | "F" | "0" => Ok(VertexValue::Bool(Some(false))),
                value => Err(invalid(format!(
                    "invalid boolean {value:?} for injection tag {name:?}"
                ))),
            },
            "int" | "number" => {
                let number =
                    parse_cue_number(raw).map_err(|_| invalid(invalid_number(name, raw)))?;
                match number {
                    CueNumber::Int(i) => Ok(VertexValue::int(i)),
                    CueNumber::Float(_) if self.ty == "int" => Err(invalid(format!(
                        "invalid int {raw:?} for injection tag {name:?}"
                    ))),
                    CueNumber::Float(f) => Ok(VertexValue::float(f)),
                }
            }
            "float" => parse_cue_float(raw)
                .map(VertexValue::float)
                .map_err(|_| invalid(invalid_number(name, raw))),
            _ => Ok(VertexValue::string(
                rscue_core::rawarg::lossy(raw).into_owned(),
            )),
        }
    }
}

fn invalid_number(name: &str, raw: &str) -> String {
    let rest = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    let detail = match rest.as_bytes() {
        [] => "invalid number",
        [b'.'] => "illegal fraction",
        [b'0', b'x' | b'X', ..] => "illegal hexadecimal number",
        [b'0', b'o', ..] => "illegal octal number",
        [b'0', b'b', ..] => "illegal binary number",
        [b'0', b'0'..=b'9', ..] => "illegal integer number",
        [b'0'..=b'9' | b'.', ..] if rest.ends_with(['e', 'E']) => "illegal exponent",
        [b'0'..=b'9' | b'.', ..] => "illegal number",
        _ => "illegal number start",
    };
    format!("invalid number for injection tag {name:?}: {detail} {raw:?}")
}

/// Lower-level engines constructed directly do not have a prepared program.
pub(crate) fn resolve_attribute(
    body: &str,
    tags: &[TagBinding],
    inject_vars: bool,
    span: Span,
) -> Injections {
    let result = TagSpec::parse(body).and_then(|spec| {
        spec.resolve(tags, inject_vars, &mut Variables::default())
            .map_err(|err| match err {
                EvalError::InvalidTag { reason, .. } => reason,
                err => err.to_string(),
            })
    });
    result.unwrap_or_else(|message| {
        smallvec::smallvec![Arc::new(VertexValue::bottom(
            BottomKind::EvalError,
            message,
            span
        ))]
    })
}

#[derive(Default)]
struct Variables(FxHashMap<String, Arc<VertexValue>>);

impl Variables {
    fn get(&mut self, name: &str) -> Result<Arc<VertexValue>, EvalError> {
        if let Some(value) = self.0.get(name) {
            return Ok(value.clone());
        }
        let error = |reason| EvalError::InvalidTag {
            raw: name.to_owned(),
            reason,
        };
        let value = match name {
            "now" => VertexValue::string(
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            ),
            "rand" => {
                let mut bytes = [0u8; 16];
                getrandom::fill(&mut bytes)
                    .map_err(|e| error(format!("could not generate a random tag value: {e}")))?;
                VertexValue::int(num_bigint::BigInt::from(u128::from_be_bytes(bytes)).into())
            }
            "os" => VertexValue::string(match std::env::consts::OS {
                "macos" => "darwin",
                os => os,
            }),
            "arch" => VertexValue::string(match std::env::consts::ARCH {
                "x86" => "386",
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
                "powerpc64" => "ppc64",
                arch => arch,
            }),
            "cwd" => VertexValue::string(
                std::env::current_dir()
                    .map_err(|e| error(e.to_string()))?
                    .to_string_lossy()
                    .into_owned(),
            ),
            "username" => VertexValue::string(
                std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .map_err(|e| error(format!("cannot resolve username: {e}")))?,
            ),
            "hostname" => VertexValue::string(
                std::env::var("HOSTNAME")
                    .or_else(|_| std::env::var("COMPUTERNAME"))
                    .map_err(|e| error(format!("cannot resolve hostname: {e}")))?,
            ),
            _ => return Err(error(format!("tag variable '{name}' not found"))),
        };
        let value = Arc::new(value);
        self.0.insert(name.to_owned(), value.clone());
        Ok(value)
    }
}

fn collect(expr: BuildExpr, flags: &mut FxHashSet<String>) {
    match expr {
        BuildExpr::Tag(name) => {
            flags.insert(name);
        }
        BuildExpr::Not(inner) => collect(*inner, flags),
        BuildExpr::And(a, b) | BuildExpr::Or(a, b) => {
            collect(*a, flags);
            collect(*b, flags);
        }
    }
}
