//! Native YAML 1.2 exporter matching Go `cue export --out yaml` semantics.

mod tag;

use rscue_core::encoding::{YamlScalarStyle, write_yaml_quoted, yaml_needs_quotes};
use rscue_core::{ValueKind, ValueView};

use crate::common::{
    bottom_error, check_non_optional_bottoms, incomplete_error, resolve_concrete_view,
    with_stack_space, write_base64, write_cue_float, write_cue_int,
};
use crate::error::{ExportError, PathNode, format_path};
use crate::format::Exporter;
use crate::options::YamlOptions;
use crate::writer::FormatWriter;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum YamlPos {
    Root,
    MapValue,
    SeqItem,
    TaggedRoot,
    TaggedSeqItem,
}

/// High-performance native YAML 1.2 exporter over [`ValueView`] and [`FormatWriter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YamlExporter {
    options: YamlOptions,
    style: YamlScalarStyle,
    omit_scalar_tag: bool,
}

impl Default for YamlExporter {
    fn default() -> Self {
        Self::new(YamlOptions::new())
    }
}

impl YamlExporter {
    /// Creates a [`YamlExporter`] with the given [`YamlOptions`].
    #[inline]
    pub const fn new(options: YamlOptions) -> Self {
        Self {
            options,
            style: YamlScalarStyle::Export,
            omit_scalar_tag: false,
        }
    }

    /// Use the standard library's scalar quoting conventions. Only
    /// `yaml.Marshal` unwraps a standalone scalar before encoding it.
    /// `yaml.MarshalStream` preserves the declaration on each document.
    pub const fn for_marshal(stream: bool) -> Self {
        Self {
            options: YamlOptions::new(),
            style: YamlScalarStyle::Marshal,
            omit_scalar_tag: !stream,
        }
    }

    fn write_value<V, W>(
        &self,
        value: &V,
        w: &mut W,
        indent: usize,
        pos: YamlPos,
        path: Option<&PathNode<'_>>,
        field_tag: Option<&str>,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        // A field annotation belongs only to the enclosing map entry.
        // A declaration stays with the value when selected or referenced.
        let kind = value.kind();
        let declared = if self.omit_scalar_tag
            && path.is_none()
            && !matches!(
                kind,
                ValueKind::Struct | ValueKind::List | ValueKind::Disjunction
            ) {
            None
        } else {
            tag::extract(value.struct_attrs())?
        };
        let tag = field_tag.or(declared.as_deref());
        if kind == ValueKind::Disjunction {
            let def = value
                .default_view()
                .ok_or_else(|| ExportError::AmbiguousDisjunction {
                    path: format_path(path),
                })?;
            return self.write_value(resolve_concrete_view(def, path)?, w, indent, pos, path, tag);
        }
        let action = tag.map_or(tag::Action::Implicit, |t| tag::action(value, t));
        let mut pos = pos;
        if let tag::Action::Explicit(label) = action {
            self.write_inline_prefix(w, pos)?;
            tag::write(w, label)?;
            if value.as_str() == Some("") || value.as_bytes() == Some(&[]) {
                return Ok(());
            }
            pos = match pos {
                YamlPos::Root => YamlPos::TaggedRoot,
                YamlPos::SeqItem => YamlPos::TaggedSeqItem,
                other => other,
            };
        }
        match kind {
            ValueKind::Struct => {
                return with_stack_space(|| self.write_struct(value, w, indent, pos, path));
            }
            ValueKind::List => {
                return with_stack_space(|| self.write_list(value, w, indent, pos, path));
            }
            ValueKind::Bottom => return Err(bottom_error(value, path)),
            _ => {}
        }
        self.write_inline_prefix(w, pos)?;
        let quoted = matches!(action, tag::Action::Quoted);
        if quoted {
            w.write_byte(b'"')?;
        }
        let missing = || incomplete_error(value, path);
        match kind {
            ValueKind::Null => w.write_str("null")?,
            ValueKind::Bool => w.write_str(if value.as_bool().ok_or_else(missing)? {
                "true"
            } else {
                "false"
            })?,
            ValueKind::Int => write_cue_int(w, value.as_int().ok_or_else(missing)?)?,
            ValueKind::Float => write_cue_float(w, value.as_float().ok_or_else(missing)?, true)?,
            ValueKind::String => {
                self.write_yaml_string(w, value.as_str().ok_or_else(missing)?, indent)?
            }
            ValueKind::Bytes => {
                let bytes = value.as_bytes().ok_or_else(missing)?;
                if tag.is_none() {
                    w.write_str("!!binary")?;
                    if !bytes.is_empty() {
                        w.write_byte(b' ')?;
                    }
                }
                write_base64(w, bytes)?;
            }
            _ => return Err(missing()),
        }
        if quoted {
            w.write_byte(b'"')?;
        }
        Ok(())
    }

    #[inline]
    fn write_inline_prefix<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        pos: YamlPos,
    ) -> Result<(), ExportError> {
        if !matches!(pos, YamlPos::Root | YamlPos::SeqItem) {
            w.write_byte(b' ')?;
        }
        Ok(())
    }

    fn write_struct<V, W>(
        &self,
        value: &V,
        w: &mut W,
        indent: usize,
        pos: YamlPos,
        path: Option<&PathNode<'_>>,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        crate::common::check_field_set(value, path)?;
        let exported_count = analyze_struct_fields(value, path)?;
        if exported_count == 0 {
            self.write_inline_prefix(w, pos)?;
            return w.write_str("{}");
        }

        let field_indent = match pos {
            YamlPos::Root | YamlPos::TaggedRoot => indent,
            YamlPos::MapValue => indent + self.options.indent,
            YamlPos::SeqItem | YamlPos::TaggedSeqItem => indent + 2,
        };

        let mut first = true;
        let len = value.struct_len();
        for i in 0..len {
            let Some((info, child)) = value.struct_field_ref(i) else {
                continue;
            };
            if !info.is_exported_data() {
                continue;
            }
            let field_path = PathNode::field(path, &info);

            if first {
                first = false;
                match pos {
                    YamlPos::Root => {
                        if field_indent > 0 {
                            w.write_spaces(field_indent)?;
                        }
                    }
                    YamlPos::MapValue | YamlPos::TaggedRoot | YamlPos::TaggedSeqItem => {
                        w.write_byte(b'\n')?;
                        w.write_spaces(field_indent)?;
                    }
                    YamlPos::SeqItem => {
                        // First key of a map inside a sequence item sits on the same line after `- `.
                    }
                }
            } else {
                w.write_byte(b'\n')?;
                w.write_spaces(field_indent)?;
            }

            write_yaml_key(w, &info.label, self.style)?;
            w.write_byte(b':')?;
            self.write_value(
                child,
                w,
                field_indent,
                YamlPos::MapValue,
                Some(&field_path),
                tag::extract(&info.attrs)?.as_deref(),
            )?;
        }

        Ok(())
    }

    fn write_list<V, W>(
        &self,
        value: &V,
        w: &mut W,
        indent: usize,
        pos: YamlPos,
        path: Option<&PathNode<'_>>,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        let len = value.list_len();
        if len == 0 {
            self.write_inline_prefix(w, pos)?;
            return w.write_str("[]");
        }

        let item_indent = match pos {
            YamlPos::Root | YamlPos::TaggedRoot => indent,
            YamlPos::MapValue => {
                if self.options.indent_sequences {
                    indent + self.options.indent
                } else {
                    indent
                }
            }
            YamlPos::SeqItem | YamlPos::TaggedSeqItem => indent + 2,
        };

        for i in 0..len {
            if i == 0 {
                match pos {
                    YamlPos::Root => {
                        if item_indent > 0 {
                            w.write_spaces(item_indent)?;
                        }
                    }
                    YamlPos::MapValue | YamlPos::TaggedRoot | YamlPos::TaggedSeqItem => {
                        w.write_byte(b'\n')?;
                        w.write_spaces(item_indent)?;
                    }
                    YamlPos::SeqItem => {
                        // First item of nested sequence sits directly after outer `- `.
                    }
                }
            } else {
                w.write_byte(b'\n')?;
                w.write_spaces(item_indent)?;
            }
            w.write_str("- ")?;
            if let Some(elem) = value.list_elem(i) {
                let elem_path = PathNode::index(path, i);
                self.write_value(
                    elem,
                    w,
                    item_indent,
                    YamlPos::SeqItem,
                    Some(&elem_path),
                    None,
                )?;
            }
        }

        Ok(())
    }

    fn write_yaml_string<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        s: &str,
        parent_indent: usize,
    ) -> Result<(), ExportError> {
        if can_use_block_scalar(s) {
            return self.write_block_scalar(w, s, parent_indent);
        }
        if s.starts_with(['#', '!']) && s.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
            // A leading # or ! would begin a comment or tag.
            w.write_byte(b'\'')?;
            for (i, part) in s.split('\'').enumerate() {
                if i > 0 {
                    w.write_str("''")?;
                }
                w.write_str(part)?;
            }
            w.write_byte(b'\'')
        } else if yaml_needs_quotes(s, false, self.style) {
            write_yaml_quoted(s, self.style, |part| w.write_str(part))
        } else {
            w.write_str(s)
        }
    }

    fn write_block_scalar<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        s: &str,
        parent_indent: usize,
    ) -> Result<(), ExportError> {
        let trailing_nls = s.bytes().rev().take_while(|&b| b == b'\n').count();
        let chomp = match trailing_nls {
            0 => "-",
            1 => "",
            _ => "+",
        };
        let core = &s[..s.len() - trailing_nls];
        let first_non_empty_starts_with_space = core
            .split('\n')
            .find(|line| !line.is_empty())
            .is_some_and(|line| line.starts_with(' ') || line.starts_with('\t'));

        w.write_byte(b'|')?;
        if first_non_empty_starts_with_space {
            w.write_fmt(format_args!("{}", self.options.indent))?;
        }
        w.write_str(chomp)?;

        let content_indent = parent_indent + self.options.indent;
        for line in core.split('\n') {
            w.write_byte(b'\n')?;
            if !line.is_empty() {
                w.write_spaces(content_indent)?;
                w.write_str(line)?;
            }
        }

        for _ in 1..trailing_nls {
            w.write_byte(b'\n')?;
        }
        Ok(())
    }
}

impl Exporter for YamlExporter {
    type Options = YamlOptions;

    #[inline]
    fn options(&self) -> &Self::Options {
        &self.options
    }

    fn export_to<V, W>(&self, value: &V, writer: &mut W) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        if self.options.document_start {
            writer.write_str("---\n")?;
        }
        self.write_value(value, writer, 0, YamlPos::Root, None, None)?;
        if self.options.trailing_newline {
            writer.write_byte(b'\n')?;
        }
        Ok(())
    }
}

fn analyze_struct_fields<V: ValueView + ?Sized>(
    value: &V,
    path: Option<&PathNode<'_>>,
) -> Result<usize, ExportError> {
    let mut exported = 0usize;
    for i in 0..value.struct_len() {
        let Some((info, child)) = value.struct_field_ref(i) else {
            continue;
        };
        let field_path = PathNode::field(path, &info);
        if !info.is_exported_data() {
            if !info.is_optional {
                check_non_optional_bottoms(child, Some(&field_path))?;
            }
            continue;
        }
        if info.is_required {
            return Err(ExportError::RequiredField {
                path: format_path(Some(&field_path)),
            });
        }
        exported += 1;
    }
    Ok(exported)
}

fn write_yaml_key<W: FormatWriter + ?Sized>(
    w: &mut W,
    key: &str,
    style: YamlScalarStyle,
) -> Result<(), ExportError> {
    if yaml_needs_quotes(key, true, style) {
        write_yaml_quoted(key, style, |part| w.write_str(part))
    } else {
        w.write_str(key)
    }
}

fn can_use_block_scalar(s: &str) -> bool {
    if !s.contains('\n') {
        return false;
    }
    let mut has_non_empty_line = false;
    for line in s.split('\n') {
        if line.ends_with(' ') || line.ends_with('\t') {
            return false;
        }
        if !line.is_empty() {
            has_non_empty_line = true;
        }
    }
    if !has_non_empty_line {
        return false;
    }
    s.chars().all(|ch| {
        ch == '\n'
            || ch == '\t'
            || (!ch.is_control()
                && !matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}' | '\u{007f}'))
    })
}

#[cfg(test)]
fn needs_yaml_quotes(s: &str, is_key: bool) -> bool {
    yaml_needs_quotes(s, is_key, YamlScalarStyle::Export)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rscue_core::{MaterializedList, MaterializedStruct, MaterializedValue};

    #[test]
    fn yaml_export_scalar_quoting_policy() {
        let medium_key = "k".repeat(513);
        let long_key = "k".repeat(1025);
        let value = MaterializedValue::Struct(
            MaterializedStruct::new()
                .with_field(&medium_key, MaterializedValue::string("2025-05-01"))
                .with_field(&long_key, MaterializedValue::string("on"))
                .with_field(
                    "key:part",
                    MaterializedValue::string("a\x00\u{85}\u{2028}\u{2029}z"),
                ),
        );
        assert_eq!(
            YamlExporter::default().export_to_string(&value).unwrap(),
            format!(
                "\"{medium_key}\": \"2025-05-01\"\n\"{long_key}\": \"on\"\n\"key:part\": \"a\\0\\N\\L\\Pz\"\n"
            )
        );
    }

    #[test]
    fn yaml_quoting_predicates_and_options() {
        assert!(needs_yaml_quotes("", false));
        assert!(needs_yaml_quotes("true", false));
        assert!(needs_yaml_quotes("12:30", false));
        assert!(needs_yaml_quotes("2025-05-01", false));
        assert!(needs_yaml_quotes("foo:bar", true));
        assert!(!needs_yaml_quotes("foo:bar", false));
        assert!(!needs_yaml_quotes("v1.2.3", false));
        assert!(!needs_yaml_quotes("--flag", false));

        let val = MaterializedValue::Struct(MaterializedStruct::new().with_field(
            "items",
            MaterializedValue::List(MaterializedList::closed(vec![
                MaterializedValue::int(1),
                MaterializedValue::int(2),
            ])),
        ));
        let no_indent_seq = YamlExporter::new(
            YamlOptions::new()
                .with_indent_sequences(false)
                .with_trailing_newline(false),
        )
        .export_to_string(&val)
        .unwrap();
        assert_eq!(no_indent_seq, "items:\n- 1\n- 2");
    }
}
