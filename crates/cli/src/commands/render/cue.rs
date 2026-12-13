//! Keep an evaluated CUE document reusable when the result still contains
//! validators. Record imports as constraints are written, after filtering out
//! hidden fields, unselected alternatives and resolved values.
use rscue_core::{FileId, VecDiagnosticSink};
use rscue_export::{ExportError, FormatWriter};
use rscue_parser::{LexerConfig, TokenKind, tokenize_all};
use rscue_stdlib::{DefaultStdlibRegistry, StdlibRegistry, pkg::package_by_name};

#[derive(Default)]
pub(super) struct Document {
    body: Vec<u8>,
    imports: Vec<&'static str>,
}

impl Document {
    pub(super) fn finish(self) -> Vec<u8> {
        let mut text = match self.imports.as_slice() {
            [] => return self.body,
            [only] => format!("import \"{only}\"\n\n"),
            _ => {
                let mut text = String::from("import (\n");
                for path in self.imports {
                    text.push_str("    \"");
                    text.push_str(path);
                    text.push_str("\"\n");
                }
                text.push_str(")\n\n");
                text
            }
        }
        .into_bytes();
        text.extend_from_slice(&self.body);
        text
    }

    // Partial calls and match constraints carry the original call, including
    // whitespace. Format it at the current field's indentation. Leave
    // literal indentation and raw contents untouched in multiline strings.
    fn format_expression(&self, source: &str) -> Option<String> {
        let is_call = source
            .split_once('(')
            .is_some_and(|(name, _)| !name.contains('/'));
        if !(is_call || source.contains("//cue:path: "))
            || source.contains("\"\"\"")
            || source.contains("'''")
        {
            return None;
        }
        let mut formatted = rscue_parser::format::format_source(source, Default::default()).ok()?;
        if formatted.ends_with('\n') {
            formatted.pop();
        }
        if !formatted.contains('\n') {
            return Some(formatted);
        }
        let prefix = self
            .body
            .rsplit(|&b| b == b'\n')
            .next()
            .unwrap_or_default()
            .iter()
            .take_while(|&&b| b == b' ')
            .count();
        let mut out = String::new();
        for (i, line) in formatted.lines().enumerate() {
            if i != 0 {
                out.push('\n');
            }
            let rest = line.trim_start_matches('\t');
            if !rest.is_empty() {
                let indentation = (line.len() - rest.len()) * 4 + if i == 0 { 0 } else { prefix };
                out.extend(std::iter::repeat_n(' ', indentation));
                out.push_str(rest);
            }
        }
        Some(out)
    }
}

impl FormatWriter for Document {
    #[inline]
    fn write_str(&mut self, text: &str) -> Result<(), ExportError> {
        self.body.write_str(text)
    }

    #[inline]
    fn write_byte(&mut self, byte: u8) -> Result<(), ExportError> {
        self.body.write_byte(byte)
    }

    #[inline]
    fn write_bytes_raw(&mut self, bytes: &[u8]) -> Result<(), ExportError> {
        self.body.write_bytes_raw(bytes)
    }

    fn write_cue_expression(&mut self, text: &str) -> Result<(), ExportError> {
        let formatted = self.format_expression(text);
        let text = formatted.as_deref().unwrap_or(text);
        if !text.contains('.') {
            return self.write_str(text);
        }
        // A composite constraint can contain several validators, including
        // inside matchN. Use the lexer to skip quoted arguments and comments.
        let tokens = tokenize_all(
            FileId::new(0),
            text,
            LexerConfig::default(),
            &mut VecDiagnosticSink::new(),
        );
        let mut offset = 0;
        for (i, triple) in tokens.windows(3).enumerate() {
            let [name, dot, member] = triple else {
                continue;
            };
            if name.kind != TokenKind::Ident
                || dot.kind != TokenKind::Dot
                || member.kind != TokenKind::Ident
                || i > 0 && tokens[i - 1].kind == TokenKind::Dot
            {
                continue;
            }
            let Some(path) = package_by_name(name.slice) else {
                continue;
            };
            if DefaultStdlibRegistry::shared()
                .lookup(path, member.slice)
                .is_none()
            {
                continue;
            }
            if !self.imports.contains(&path) {
                self.imports.push(path);
            }
            // The diagnostic description may include a full import path,
            // e.g. encoding/json.Valid(). In source only the package name
            // qualifies the symbol.
            if let Some((parent, _)) = path.rsplit_once('/')
                && i >= 2
                && tokens[i - 1].kind == TokenKind::Slash
                && tokens[i - 2].slice == parent
            {
                self.write_str(&text[offset..tokens[i - 2].span.start as usize])?;
                offset = name.span.start as usize;
            }
        }
        self.write_str(&text[offset..])
    }
}
