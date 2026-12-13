//! Document snapshots. Byte spans are internal, while LSP positions count
//! UTF-16 code units and treat CRLF as a single line ending.
use rscue_core::{Diagnostic, FileId, Span, VecDiagnosticSink};
use rscue_parser::{self as ast, AstArena, AstVisitor, Expr, FieldLabelKind, visit};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Position {
    pub line: usize,
    pub character: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Deserialize)]
pub(super) struct Change {
    pub range: Option<Range>,
    pub text: String,
}

#[derive(Default)]
struct Lines(Vec<usize>);
impl Lines {
    fn new(text: &str) -> Self {
        let mut lines = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' || (b == b'\r' && text.as_bytes().get(i + 1) != Some(&b'\n')) {
                lines.push(i + 1);
            }
        }
        Self(lines)
    }

    fn position(&self, text: &str, offset: usize) -> Position {
        let offset = text.floor_char_boundary(offset.min(text.len()));
        let line = self.0.partition_point(|&start| start <= offset) - 1;
        let character = text[self.0[line]..offset]
            .trim_end_matches(['\r', '\n'])
            .encode_utf16()
            .count();
        Position { line, character }
    }

    fn offset(&self, text: &str, pos: Position) -> Option<usize> {
        let start = *self.0.get(pos.line)?;
        let end = self.0.get(pos.line + 1).copied().unwrap_or(text.len());
        let line = text[start..end].trim_end_matches(['\r', '\n']);
        let mut n = 0;
        for (i, c) in line.char_indices() {
            if n == pos.character {
                return Some(start + i);
            }
            n += c.len_utf16();
            if n > pos.character {
                return None;
            }
        }
        // LSP clamps character positions beyond the end of the line.
        Some(start + line.len())
    }
}

pub(super) type Path = Vec<String>;

pub(super) struct Symbol {
    pub path: Path,
    pub selection: Span,
    pub span: Span,
    pub kind: i32,
    pub import: Option<String>,
    pub file_local: bool,
}

pub(super) struct Usage {
    pub scope: Path,
    pub target: Path,
    pub span: Span,
}

pub(super) struct Document {
    pub version: i64,
    pub text: String,
    lines: Lines,
    pub package: Option<String>,
    pub symbols: Vec<Symbol>,
    pub uses: Vec<Usage>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Document {
    pub fn new(version: i64, text: String) -> Self {
        let mut sink = VecDiagnosticSink::new();
        let (tree, arena) = ast::parse_file(FileId::new(0), &text, &mut sink);
        let mut index = Index::default();
        index.visit_file(&arena, &tree);
        Self {
            package: tree.package.map(|p| arena.str(p.name.name).to_owned()),
            lines: Lines::new(&text),
            text,
            version,
            symbols: index.symbols,
            uses: index.uses,
            diagnostics: sink.into_diagnostics(),
        }
    }

    /// Apply all edits in order against a scratch buffer. A malformed range
    /// invalidates the whole notification, never just part of a batch.
    pub fn change(&mut self, version: i64, changes: Vec<Change>) -> bool {
        if version <= self.version || changes.is_empty() {
            return false;
        }
        let mut text = self.text.clone();
        for Change {
            range,
            text: replacement,
        } in changes
        {
            if let Some(range) = range {
                let lines = Lines::new(&text);
                let Some(start) = lines.offset(&text, range.start) else {
                    return false;
                };
                let Some(end) = lines.offset(&text, range.end) else {
                    return false;
                };
                if end < start {
                    return false;
                }
                text.replace_range(start..end, &replacement);
            } else {
                text = replacement;
            }
        }
        *self = Self::new(version, text);
        true
    }

    pub fn offset(&self, pos: Position) -> Option<usize> {
        self.lines.offset(&self.text, pos)
    }
    pub fn range(&self, span: Span) -> Range {
        self.range_at(span.start as usize, span.end as usize)
    }
    pub fn range_at(&self, start: usize, end: usize) -> Range {
        Range {
            start: self.lines.position(&self.text, start),
            end: self.lines.position(&self.text, end),
        }
    }
    pub fn source(&self, span: Span) -> &str {
        self.text
            .get(span.start as usize..span.end as usize)
            .unwrap_or_default()
    }
    pub fn scope_at(&self, offset: usize) -> &[String] {
        self.symbols
            .iter()
            .filter(|s| contains(s.span, offset))
            .max_by_key(|s| s.path.len())
            .map_or(&[], |s| &s.path[..s.path.len().saturating_sub(1)])
    }
}

pub(super) fn contains(span: Span, offset: usize) -> bool {
    (span.start as usize..=span.end as usize).contains(&offset)
}

#[derive(Default)]
struct Index {
    symbols: Vec<Symbol>,
    uses: Vec<Usage>,
    scope: Path,
}

impl AstVisitor for Index {
    fn visit_import_spec(&mut self, a: &AstArena, spec: &ast::ImportSpec) {
        let path = a.str(spec.path);
        let (name, selection) = if let Some(alias) = spec.alias {
            (a.str(alias.name), alias.span)
        } else {
            (
                spec.pkg_qualifier.map_or_else(
                    || rscue_loader::module::parse_import_path(path).qualifier,
                    |id| a.str(id),
                ),
                spec.path_span,
            )
        };
        self.symbols.push(Symbol {
            path: vec![name.into()],
            selection,
            span: spec.span,
            kind: 2,
            import: Some(path.to_owned()),
            file_local: true,
        });
    }

    fn visit_field(&mut self, a: &AstArena, id: ast::FieldId) {
        let field = a.field(id);
        let old = self.scope.len();
        for label in a.field_labels(field.labels) {
            let name = match label.kind {
                FieldLabelKind::Ident(i) => a.str(i.name),
                FieldLabelKind::String(s) => a.str(s.value),
                _ => {
                    self.visit_field_label(a, label);
                    continue;
                }
            };
            self.scope.push(name.into());
            let kind = if name.starts_with('#') || name.starts_with("_#") {
                5
            } else {
                8
            };
            self.symbols.push(Symbol {
                path: self.scope.clone(),
                selection: label.span,
                span: Span::new(field.span.file, label.span.start, field.span.end),
                kind,
                import: None,
                file_local: false,
            });
        }
        self.visit_expr(a, field.value);
        self.scope.truncate(old);
    }

    fn visit_let_decl(&mut self, a: &AstArena, decl: &ast::LetDecl) {
        let mut path = self.scope.clone();
        path.push(a.str(decl.name.name).into());
        self.symbols.push(Symbol {
            path,
            selection: decl.name.span,
            span: decl.span,
            kind: 13,
            import: None,
            file_local: true,
        });
        self.visit_expr(a, decl.value);
    }

    fn visit_expr(&mut self, a: &AstArena, id: ast::ExprId) {
        let mut parts = vec![];
        if selector(a, id, &mut parts) {
            let mut target = vec![];
            for (part, span) in parts {
                target.push(part.to_owned());
                self.uses.push(Usage {
                    scope: self.scope[..self.scope.len().saturating_sub(1)].to_vec(),
                    target: target.clone(),
                    span,
                });
            }
        } else {
            visit::walk_expr(self, a, id);
        }
    }
}

fn selector<'a>(a: &'a AstArena, id: ast::ExprId, parts: &mut Vec<(&'a str, Span)>) -> bool {
    let (name, span) = match *a.expr(id) {
        Expr::Ident(i) => (a.str(i.name), i.span),
        Expr::Selector { base, sel, .. } => {
            if !selector(a, base, parts) {
                return false;
            }
            match sel {
                ast::Selector::Ident(i) => (a.str(i.name), i.span),
                ast::Selector::String(s) => (a.str(s.value), s.span),
            }
        }
        Expr::Index { base, index, .. } => {
            let Expr::String(s) = a.expr(index) else {
                return false;
            };
            if !selector(a, base, parts) {
                return false;
            }
            (a.str(s.value), s.span)
        }
        _ => return false,
    };
    parts.push((name, span));
    true
}
