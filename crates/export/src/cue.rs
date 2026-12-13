//! Canonical CUE formatter (`cue eval` / `--out cue`) supporting both concrete and symbolic values.

use rscue_core::{Attr, BoundOp, LabelKind, ValueKind, ValueView};

use crate::common::{
    bottom_error, check_non_optional_bottoms, incomplete_error, resolve_concrete_view,
    with_stack_space, write_cue_float, write_cue_int,
};
use crate::error::{ExportError, PathNode, format_path};
use crate::format::Exporter;
use crate::options::CueOptions;
use crate::writer::FormatWriter;

mod inline;

const CLI_LINE_WIDTH: usize = 120;
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Canonical CUE exporter (`cue eval` / `--out cue`) supporting concrete data as well as
/// symbolic schemas, bounds, disjunctions, defaults, validators, pattern constraints, and attributes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CueExporter {
    options: CueOptions,
    cli_layout: bool,
    inline_errors: bool,
    documentation: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StructLayout {
    Compact,
    Expanded,
    WithEllipsis,
}

impl CueExporter {
    /// Creates a [`CueExporter`] with the specified [`CueOptions`].
    #[inline]
    pub const fn new(options: CueOptions) -> Self {
        Self {
            options,
            cli_layout: false,
            inline_errors: false,
            documentation: false,
        }
    }

    /// Render the CUE CLI's compact nested fields, aligned values and inline list
    /// elements. This view elides closedness like `cue eval`; leave it disabled
    /// to retain explicit `close` calls when serializing schemas.
    pub const fn with_cli_layout(mut self, enabled: bool) -> Self {
        self.cli_layout = enabled;
        self
    }

    /// Emit field documentation when the source provides it.
    pub const fn with_documentation(mut self, enabled: bool) -> Self {
        self.documentation = enabled;
        self
    }

    /// Creates a [`CueExporter`] configured for `cue eval` defaults.
    #[inline]
    pub const fn eval() -> Self {
        Self::new(CueOptions::eval())
    }

    /// Creates a [`CueExporter`] configured for `cue eval -a` (`--all`).
    #[inline]
    pub const fn all() -> Self {
        Self::new(CueOptions::all())
    }

    /// Creates a [`CueExporter`] configured for concrete `--out cue` export.
    #[inline]
    pub const fn concrete() -> Self {
        Self::new(CueOptions::export())
    }

    fn write_indent<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        level: usize,
    ) -> Result<(), ExportError> {
        if level == 0 {
            return Ok(());
        }
        if self.options.use_tabs {
            w.write_tabs(level)
        } else {
            w.write_spaces(level * self.options.indent)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_value<V, W>(
        &self,
        value: &V,
        w: &mut W,
        depth: usize,
        path: Option<&PathNode<'_>>,
        is_root: bool,
        in_definition: bool,
        allow_multiline: bool,
        allow_trailing_comment: bool,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        if self.cli_layout
            && !self.options.concrete_only
            && value.kind() == ValueKind::Bottom
            && let Some(partial) = value.incomplete_expression()
        {
            w.write_cue_expression(partial.expression)?;
            if let Some(conjunct) = partial.conjunct {
                w.write_str(" & ")?;
                if conjunct.kind() == ValueKind::List {
                    return self.write_list(conjunct, w, depth, path, partial.ellipsis, None);
                }
                if conjunct.kind() == ValueKind::Struct && partial.ellipsis.is_some() {
                    return self.write_struct(
                        conjunct,
                        w,
                        depth,
                        path,
                        false,
                        in_definition,
                        StructLayout::WithEllipsis,
                    );
                }
                self.write_value(
                    conjunct,
                    w,
                    depth,
                    path,
                    false,
                    in_definition,
                    true,
                    allow_trailing_comment,
                )?;
            }
            return Ok(());
        }
        if self.inline_errors && self.invalid_leaf(value) {
            w.write_str("_|_")?;
            if allow_trailing_comment && self.options.show_bottom_comments {
                self.write_error_comment(value, w, path)?;
            }
            return Ok(());
        }
        match value.kind() {
            ValueKind::Top => {
                if self.options.concrete_only {
                    Err(incomplete_error(value, path))
                } else {
                    w.write_byte(b'_')
                }
            }
            ValueKind::Bottom => {
                if self.options.concrete_only {
                    Err(bottom_error(value, path))
                } else if self.cli_layout
                    && value
                        .bottom_info()
                        .is_some_and(|info| info.kind == rscue_core::BottomKind::Cycle)
                {
                    w.write_byte(b'_')
                } else {
                    w.write_str("_|_")?;
                    if allow_trailing_comment
                        && self.options.show_bottom_comments
                        && let Some(info) = value.bottom_info()
                        && !info.message.is_empty()
                    {
                        w.write_str(" // ")?;
                        write_single_line_comment(w, &info.message)?;
                    }
                    Ok(())
                }
            }
            ValueKind::Null => w.write_str("null"),
            ValueKind::Bool => match value.as_bool() {
                Some(b) => w.write_str(if b { "true" } else { "false" }),
                None if !self.options.concrete_only => w.write_str("bool"),
                None => Err(incomplete_error(value, path)),
            },
            ValueKind::Int => match value.as_int() {
                Some(n) => write_cue_int(w, n),
                None if !self.options.concrete_only => w.write_str("int"),
                None => Err(incomplete_error(value, path)),
            },
            ValueKind::Float => match value.as_float() {
                Some(f) => write_cue_float(w, f, true),
                None if !self.options.concrete_only => w.write_str("float"),
                None => Err(incomplete_error(value, path)),
            },
            ValueKind::Number => {
                if self.options.concrete_only {
                    Err(incomplete_error(value, path))
                } else {
                    w.write_str("number")
                }
            }
            ValueKind::String => match value.as_str() {
                Some(s) => {
                    if allow_multiline && can_use_cue_multiline(s) {
                        self.write_multiline_string(w, s, depth)
                    } else {
                        write_cue_string(w, s)
                    }
                }
                None if !self.options.concrete_only => w.write_str("string"),
                None => Err(incomplete_error(value, path)),
            },
            ValueKind::Bytes => match value.as_bytes() {
                Some(bytes) => write_cue_bytes(w, bytes),
                None if !self.options.concrete_only => w.write_str("bytes"),
                None => Err(incomplete_error(value, path)),
            },
            ValueKind::Struct => {
                with_stack_space(|| {
                    self.write_struct(value, w, depth, path, is_root, in_definition, StructLayout::Compact)
                })
            }
            ValueKind::List => with_stack_space(|| self.write_list(value, w, depth, path, None, None)),
            ValueKind::Bound => {
                if self.options.concrete_only {
                    Err(incomplete_error(value, path))
                } else {
                    self.write_bounds(value, w, depth, path)
                }
            }
            ValueKind::Disjunction => {
                if self.options.concrete_only || self.options.resolve_defaults {
                    if let Some(def) = value.default_view() {
                        let resolved = if self.options.concrete_only && !self.inline_errors {
                            resolve_concrete_view(def, path)?
                        } else {
                            def
                        };
                        return self.write_value(
                            resolved,
                            w,
                            depth,
                            path,
                            is_root,
                            in_definition,
                            allow_multiline,
                            allow_trailing_comment,
                        );
                    }
                    if self.options.concrete_only {
                        return Err(ExportError::AmbiguousDisjunction {
                            path: format_path(path),
                        });
                    }
                }
                self.write_disjunction(value, w, depth, path, in_definition)
            }
            ValueKind::Validator => {
                if self.options.concrete_only {
                    Err(incomplete_error(value, path))
                } else if let Some(validator) = value.validator() {
                    w.write_cue_expression(&validator.describe())
                } else {
                    w.write_str("_")
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_struct<V, W>(
        &self,
        value: &V,
        w: &mut W,
        depth: usize,
        path: Option<&PathNode<'_>>,
        is_root: bool,
        in_definition: bool,
        style: StructLayout,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        if self.options.concrete_only && !self.inline_errors {
            crate::common::check_field_set(value, path)?;
        }
        let emit_close = !self.cli_layout
            && !self.options.concrete_only
            && value.struct_is_closed()
            && !in_definition;

        let visible_attrs = if self.options.include_attributes {
            collect_dedup_attrs(value.struct_attrs())
        } else {
            Vec::new()
        };

        let use_braces = !is_root || self.options.top_level_braces || emit_close;
        let inner_depth = if use_braces { depth + 1 } else { depth };
        let mut visible_fields = 0usize;
        let mut layout = Vec::new();
        let align = self.cli_layout && value.struct_len() > 1;
        if align {
            layout.reserve(value.struct_len());
        }
        for i in 0..value.struct_len() {
            let Some((info, child)) = value.struct_field_ref(i) else {
                continue;
            };
            let field_path = PathNode::field(path, &info.label);
            if !self.should_include_field(&info) {
                if self.options.concrete_only && !self.inline_errors && !info.is_optional {
                    check_non_optional_bottoms(child, Some(&field_path))?;
                }
                continue;
            }
            if self.options.concrete_only && !self.inline_errors && info.is_required {
                return Err(ExportError::RequiredField {
                    path: format_path(Some(&field_path)),
                });
            }
            if align {
                let mut row = self.field_layout(&info, child, inner_depth * self.options.indent)?;
                row.starts_group = self.documentation && value.field_documentation(i).is_some();
                layout.push(row);
            }
            visible_fields += 1;
        }
        align_fields(&mut layout);

        // CLI evaluation displays actual fields. Keep patterns in the
        // schema-preserving library output used by def and trim.
        let visible_patterns = if self.cli_layout || self.options.concrete_only {
            0
        } else {
            value.pattern_constraint_len()
        };

        let pending = if self.inline_errors && self.options.concrete_only {
            value.pending_fields()
        } else {
            None
        };
        let total_items = visible_attrs.len()
            + visible_fields
            + visible_patterns
            + usize::from(style == StructLayout::WithEllipsis);

        if total_items == 0 && pending.is_none() {
            return if is_root && self.cli_layout && !self.options.top_level_braces {
                Ok(())
            } else if emit_close {
                w.write_str("close({})")
            } else {
                w.write_str("{}")
            };
        }

        if self.cli_layout
            && style == StructLayout::Compact
            && !is_root
            && let Some((info, child)) = self.singleton(value)
        {
            w.write_byte(b'{')?;
            self.write_field(w, &info, child, depth, path, None)?;
            return w.write_byte(b'}');
        }
        if use_braces {
            if emit_close {
                w.write_str("close({")?;
            } else {
                w.write_byte(b'{')?;
            }
            w.write_byte(b'\n')?;
        }

        let mut need_newline = false;

        if let Some(error) = pending {
            self.write_indent(w, inner_depth)?;
            w.write_str("_|_")?;
            if self.options.show_bottom_comments {
                inline::write_bottom_comment(w, path, &error)?;
            }
            need_newline = true;
        }

        // 1. Struct-level attributes
        for attr in &visible_attrs {
            if need_newline {
                w.write_byte(b'\n')?;
            }
            need_newline = true;
            self.write_indent(w, inner_depth)?;
            write_attr(w, attr)?;
        }

        // 2. Pattern constraints
        if visible_patterns > 0 {
            for i in 0..visible_patterns {
                let Some((pat, val)) = value.pattern_constraint(i) else {
                    continue;
                };
                if need_newline {
                    w.write_byte(b'\n')?;
                }
                need_newline = true;
                self.write_indent(w, inner_depth)?;
                w.write_byte(b'[')?;
                self.write_value(pat, w, inner_depth, path, false, false, false, false)?;
                w.write_str("]: ")?;
                self.write_value(val, w, inner_depth, path, false, false, true, true)?;
            }
        }

        // 3. Regular / definition / hidden / optional fields
        let mut rows = layout.into_iter();
        for i in 0..value.struct_len() {
            let Some((info, child)) = value.struct_field_ref(i) else {
                continue;
            };
            if !self.should_include_field(&info) {
                continue;
            }
            if need_newline {
                w.write_byte(b'\n')?;
            }
            if self.documentation
                && let Some(doc) = value.field_documentation(i)
            {
                if doc.blank_before && need_newline {
                    w.write_byte(b'\n')?;
                }
                for line in doc.text.lines() {
                    self.write_indent(w, inner_depth)?;
                    w.write_str(line)?;
                    w.write_byte(b'\n')?;
                }
            }
            need_newline = true;
            self.write_indent(w, inner_depth)?;

            self.write_field(w, &info, child, inner_depth, path, rows.next())?;
        }

        if style == StructLayout::WithEllipsis {
            if need_newline {
                w.write_byte(b'\n')?;
            }
            self.write_indent(w, inner_depth)?;
            w.write_str("...")?;
        }

        if use_braces {
            w.write_byte(b'\n')?;
            self.write_indent(w, depth)?;
            w.write_byte(b'}')?;
            if emit_close {
                w.write_byte(b')')?;
            }
        }

        Ok(())
    }

    /// Shorthand is only correct if it preserves every visible constraint and
    /// does not bypass checks for omitted fields during concrete export.
    fn singleton<'a, V: ValueView + ?Sized>(
        &self,
        value: &'a V,
    ) -> Option<(
        std::borrow::Cow<'a, rscue_core::FieldInfo>,
        &'a dyn ValueView,
    )> {
        if value.kind() != ValueKind::Struct
            || (self.options.concrete_only && value.struct_has_pending_fields())
            || (self.options.include_attributes && !value.struct_attrs().is_empty())
            || (!self.cli_layout
                && !self.options.concrete_only
                && value.pattern_constraint_len() != 0)
        {
            return None;
        }
        let mut field = None;
        for i in 0..value.struct_len() {
            let Some((info, child)) = value.struct_field_ref(i) else {
                continue;
            };
            if self.should_include_field(&info) {
                if field.is_some()
                    || (self.options.concrete_only && info.is_required)
                    || (self.documentation && value.field_documentation(i).is_some())
                {
                    return None;
                }
                field = Some((info, child));
            } else if self.options.concrete_only
                && !self.inline_errors
                && !info.is_optional
                && check_non_optional_bottoms(child, None).is_err()
            {
                // The full writer reports a bottom under the original path.
                return None;
            }
        }
        field
    }

    fn field_layout(
        &self,
        info: &rscue_core::FieldInfo,
        child: &dyn ValueView,
        column: usize,
    ) -> Result<FieldLayout, ExportError> {
        let mut width = if is_valid_unquoted_label(&info.label, info.label_kind) {
            info.label.chars().count()
        } else {
            let mut label = String::new();
            write_cue_string(&mut label, &info.label)?;
            label.chars().count()
        };
        width += usize::from(info.is_optional || info.is_required);
        if (!self.options.include_attributes || info.attrs.is_empty())
            && let Some((nested, value)) = self.singleton(child)
        {
            let mut row =
                with_stack_space(|| self.field_layout(&nested, value, column + width + 2))?;
            if row.labels != 0 {
                row.width += width + 2;
                row.labels += 1;
            }
            return Ok(row);
        }
        // Braced structs, multiline strings, and lists with multiline elements
        // start a new alignment group on either side.
        let mut list = None;
        let multiline = match child.kind() {
            ValueKind::Struct => {
                child.struct_len() > 0 || (!self.cli_layout && child.pattern_constraint_len() > 0)
            }
            ValueKind::String => child.as_str().is_some_and(can_use_cue_multiline),
            ValueKind::List => {
                let layout = self.list_layout(child, column + width + 2)?;
                list = Some(layout);
                !matches!(layout, ListLayout::Inline { .. })
            }
            _ => false,
        };
        // Only annotated, single-line fields participate in the extra
        // column. Reuse list measurements and the scalar encoders. The
        // formatter aligns by Unicode code point, not by UTF-8 byte count.
        let mut attr_width = 0;
        if !multiline && self.options.include_attributes && !info.attrs.is_empty() {
            let length = match (list, child.kind()) {
                (Some(ListLayout::Inline { room }), _) => CLI_LINE_WIDTH
                    .saturating_sub(usize::from(room) + column + width + 2)
                    .max(2),
                (_, ValueKind::Struct) => 2, // empty struct
                (_, ValueKind::Bottom | ValueKind::Disjunction) => 0,
                _ => {
                    let mut measured = LineWidth::<{ u16::MAX as usize }>(0);
                    self.write_value(child, &mut measured, 0, None, false, false, false, false)?;
                    measured.0
                }
            };
            attr_width = u16::try_from(length).unwrap_or_default();
        }
        Ok(FieldLayout {
            attr_width,
            width: if multiline { 0 } else { width },
            labels: usize::from(!multiline),
            starts_group: false,
            list,
        })
    }

    fn write_field<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        info: &rscue_core::FieldInfo,
        child: &dyn ValueView,
        depth: usize,
        path: Option<&PathNode<'_>>,
        row: Option<FieldLayout>,
    ) -> Result<(), ExportError> {
        // Single fields skip alignment but their labels still count toward
        // the line limit. Measure the entire shorthand chain only once.
        let row = match row {
            Some(row) => row,
            None if self.cli_layout
                && matches!(child.kind(), ValueKind::List | ValueKind::Struct) =>
            {
                let mut row = self.field_layout(info, child, depth * self.options.indent)?;
                row.width = 0;
                row.attr_width = 0;
                row
            }
            None => FieldLayout::default(),
        };
        let padding = row.width;
        write_cue_label(w, &info.label, info.label_kind)?;
        match info.presence() {
            rscue_core::FieldPresence::Optional => w.write_byte(b'?')?,
            rscue_core::FieldPresence::Required => w.write_byte(b'!')?,
            rscue_core::FieldPresence::Regular => {}
        }
        w.write_str(": ")?;
        let field_path = PathNode::field(path, &info.label);
        let has_attrs = self.options.include_attributes && !info.attrs.is_empty();
        if self.inline_errors && self.options.concrete_only && info.is_required {
            w.write_spaces(padding)?;
            w.write_str("_|_")?;
            if self.options.show_bottom_comments {
                inline::write_comment(w, Some(&field_path), "field is required but not present")?;
            }
            return Ok(());
        }
        if self.cli_layout
            && !has_attrs
            && let Some((nested, value)) = self.singleton(child)
        {
            return with_stack_space(|| {
                self.write_field(w, &nested, value, depth, Some(&field_path), Some(row))
            });
        }
        w.write_spaces(padding)?;
        if let Some(layout) = row.list {
            with_stack_space(|| {
                self.write_list(child, w, depth, Some(&field_path), None, Some(layout))
            })?;
        } else {
            self.write_value(
                child,
                w,
                depth,
                Some(&field_path),
                false,
                info.label_kind.is_definition(),
                true,
                !has_attrs,
            )?;
        }
        if has_attrs {
            w.write_spaces(usize::from(row.attr_width))?;
            for attr in collect_dedup_attrs(&info.attrs) {
                w.write_byte(b' ')?;
                write_attr(w, attr)?;
            }
        }
        Ok(())
    }

    fn list_layout<V: ValueView + ?Sized>(
        &self,
        value: &V,
        column: usize,
    ) -> Result<ListLayout, ExportError> {
        // Brackets and separators cost two columns per element. Measure
        // scalars using their CUE encoders without buffering the output.
        let mut width = LineWidth(column + 2 * value.list_len());
        let mut expand = self.cli_layout && width.0 > CLI_LINE_WIDTH;
        let mut structs_only = true;
        let elements = (0..value.list_len()).filter_map(|i| value.list_elem(i));
        let tail = (!self.cli_layout && !self.options.concrete_only && value.list_is_open())
            .then(|| value.list_open_elem())
            .flatten();
        for elem in elements.chain(tail) {
            if self.inline_errors && self.needs_error_line(elem) {
                expand = true;
                structs_only &= elem.kind() == ValueKind::Struct;
            }
            if self.cli_layout {
                if elem.kind() != ValueKind::Struct {
                    structs_only = false;
                    if !expand {
                        width.add_scalar(elem)?;
                        expand = width.0 > CLI_LINE_WIDTH
                            || elem.as_str().is_some_and(can_use_cue_multiline);
                    }
                } else {
                    expand |= elem.struct_len() > 1 || elem.pattern_constraint_len() > 0;
                }
            } else if element_prefers_multiline(elem) {
                return Ok(ListLayout::Multiline);
            }
            if expand && !structs_only {
                return Ok(ListLayout::Multiline);
            }
        }
        Ok(if expand {
            ListLayout::Braced
        } else {
            ListLayout::Inline {
                room: CLI_LINE_WIDTH.saturating_sub(width.0) as u8,
            }
        })
    }

    fn write_list<V, W>(
        &self,
        value: &V,
        w: &mut W,
        depth: usize,
        path: Option<&PathNode<'_>>,
        ellipsis: Option<&str>,
        layout: Option<ListLayout>,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        let len = value.list_len();
        // The CLI displays just the fixed prefix of an ordinary list.
        // A deferred validator must retain the type of future elements.
        let has_open_tail = ellipsis.is_some()
            || !self.cli_layout && !self.options.concrete_only && value.list_is_open();

        if len == 0 && !has_open_tail {
            return w.write_str("[]");
        }

        let layout = match layout {
            Some(layout) => layout,
            None => self.list_layout(value, depth * self.options.indent)?,
        };
        let multiline = layout == ListLayout::Multiline;
        w.write_byte(b'[')?;
        let inner_depth = depth + 1;
        let mut wrote_any = false;
        let mut wrote_comma = false;

        for i in 0..len {
            let Some(elem) = value.list_elem(i) else {
                continue;
            };
            if wrote_any {
                if !wrote_comma {
                    w.write_byte(b',')?;
                }
                wrote_comma = false;
                if multiline {
                    w.write_byte(b'\n')?;
                    self.write_indent(w, inner_depth)?;
                } else {
                    w.write_byte(b' ')?;
                }
            } else {
                wrote_any = true;
                if multiline {
                    w.write_byte(b'\n')?;
                    self.write_indent(w, inner_depth)?;
                }
            }

            let elem_path = PathNode::index(path, i);
            if self.inline_errors && self.invalid_leaf(elem) {
                w.write_str("_|_,")?;
                wrote_comma = true;
                if self.options.show_bottom_comments {
                    self.write_error_comment(elem, w, Some(&elem_path))?;
                }
                continue;
            }
            if layout == ListLayout::Braced {
                self.write_struct(
                    elem,
                    w,
                    depth,
                    Some(&elem_path),
                    false,
                    false,
                    StructLayout::Expanded,
                )?;
                continue;
            }
            self.write_value(
                elem,
                w,
                if multiline { inner_depth } else { depth },
                Some(&elem_path),
                false,
                false,
                multiline,
                false,
            )?;
        }

        if has_open_tail {
            if wrote_any {
                if !wrote_comma {
                    w.write_byte(b',')?;
                }
                wrote_comma = false;
                if multiline {
                    w.write_byte(b'\n')?;
                    self.write_indent(w, inner_depth)?;
                } else {
                    w.write_byte(b' ')?;
                }
            } else if multiline {
                w.write_byte(b'\n')?;
                self.write_indent(w, inner_depth)?;
            }

            w.write_str("...")?;
            if let Some(ty) = ellipsis.filter(|ty| !ty.is_empty()) {
                w.write_cue_expression(ty)?;
            } else if let Some(tail) = value.list_open_elem()
                && !tail.is_top()
            {
                self.write_value(
                    tail,
                    w,
                    if multiline { inner_depth } else { depth },
                    path,
                    false,
                    false,
                    multiline,
                    false,
                )?;
            }
        }

        if multiline {
            w.write_str(if wrote_comma { "\n" } else { ",\n" })?;
            self.write_indent(w, depth)?;
        }
        w.write_byte(b']')
    }

    fn write_bounds<V, W>(
        &self,
        value: &V,
        w: &mut W,
        depth: usize,
        path: Option<&PathNode<'_>>,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        let len = value.bound_len();
        if len == 0 {
            return w.write_byte(b'_');
        }
        for i in 0..len {
            let Some((op, rhs)) = value.bound_at(i) else {
                continue;
            };
            if i > 0 {
                w.write_str(" & ")?;
            }
            write_bound_op(w, op)?;
            let needs_parens = matches!(rhs.kind(), ValueKind::Disjunction)
                || (rhs.kind() == ValueKind::Bound && rhs.bound_len() > 1);
            if needs_parens {
                w.write_byte(b'(')?;
            }
            self.write_value(rhs, w, depth, path, false, false, false, false)?;
            if needs_parens {
                w.write_byte(b')')?;
            }
        }
        Ok(())
    }

    fn write_disjunction<V, W>(
        &self,
        value: &V,
        w: &mut W,
        depth: usize,
        path: Option<&PathNode<'_>>,
        in_definition: bool,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        let len = value.disjunction_len();
        if len == 0 {
            return w.write_byte(b'_');
        }
        for i in 0..len {
            let Some((is_default, branch)) = value.disjunction_variant(i) else {
                continue;
            };
            if i > 0 {
                w.write_str(" | ")?;
            }
            if is_default {
                w.write_byte(b'*')?;
            }
            let needs_parens = branch.kind() == ValueKind::Disjunction
                || (is_default && branch.kind() == ValueKind::Bound && branch.bound_len() > 1);
            if needs_parens {
                w.write_byte(b'(')?;
            }
            self.write_value(branch, w, depth, path, false, in_definition, false, false)?;
            if needs_parens {
                w.write_byte(b')')?;
            }
        }
        Ok(())
    }

    fn write_multiline_string<W: FormatWriter + ?Sized>(
        &self,
        w: &mut W,
        s: &str,
        depth: usize,
    ) -> Result<(), ExportError> {
        let hashes = required_hash_count(s);
        let content_depth = depth + 1;

        for _ in 0..hashes {
            w.write_byte(b'#')?;
        }
        w.write_str("\"\"\"\n")?;

        for line in s.split('\n') {
            if !line.is_empty() {
                self.write_indent(w, content_depth)?;
                write_cue_string_body(w, line, true, hashes)?;
            }
            w.write_byte(b'\n')?;
        }

        self.write_indent(w, content_depth)?;
        w.write_str("\"\"\"")?;
        for _ in 0..hashes {
            w.write_byte(b'#')?;
        }
        Ok(())
    }

    #[inline]
    fn should_include_field(&self, info: &rscue_core::FieldInfo) -> bool {
        if info.is_optional && !self.options.include_optional {
            return false;
        }
        match info.label_kind {
            LabelKind::Regular => !info.is_definition && !info.is_hidden,
            LabelKind::Definition => self.options.include_definitions,
            LabelKind::Hidden => self.options.include_hidden,
            LabelKind::HiddenDefinition => {
                self.options.include_definitions && self.options.include_hidden
            }
            LabelKind::Index => !self.options.concrete_only,
            LabelKind::Let | LabelKind::Alias => false,
        }
    }
}

impl Exporter for CueExporter {
    type Options = CueOptions;

    #[inline]
    fn options(&self) -> &Self::Options {
        &self.options
    }

    fn export_to<V, W>(&self, value: &V, writer: &mut W) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        self.export_at_path(value, writer, "")
    }
}

impl CueExporter {
    /// Write a selected value while retaining its full path in inline errors.
    /// The prefix is a formatted CUE path and does not wrap the rendered value.
    pub fn export_at_path<V, W>(
        &self,
        value: &V,
        writer: &mut W,
        prefix: &str,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        self.export_at_paths(value, writer, prefix, prefix)
    }

    /// Keep conflicts on the original shared value while reporting incomplete
    /// fields under the path selected by the caller.
    pub fn export_at_paths<V, W>(
        &self,
        value: &V,
        writer: &mut W,
        selected: &str,
        conflict: &str,
    ) -> Result<(), ExportError>
    where
        V: ValueView + ?Sized,
        W: FormatWriter + ?Sized,
    {
        let prefixes = crate::error::Prefixes { selected, conflict };
        let path = (!selected.is_empty()).then(|| PathNode::root(&prefixes));
        self.write_value(value, writer, 0, path.as_ref(), true, false, true, true)?;
        if self.options.trailing_newline {
            writer.write_byte(b'\n')?;
        }
        Ok(())
    }
}

/// Count Unicode scalar values after escaping, stopping once the line
/// no longer fits. Nested containers choose their own layout.
struct LineWidth<const LIMIT: usize = CLI_LINE_WIDTH>(usize);

impl<const LIMIT: usize> FormatWriter for LineWidth<LIMIT> {
    fn write_str(&mut self, s: &str) -> Result<(), ExportError> {
        self.0 += s
            .chars()
            .take((LIMIT + 1).saturating_sub(self.0))
            .count();
        Ok(())
    }
}

impl LineWidth {
    fn add_scalar(&mut self, value: &dyn ValueView) -> Result<(), ExportError> {
        match value.kind() {
            ValueKind::String => match value.as_str() {
                Some(s) if s.len() > CLI_LINE_WIDTH * 4 => self.0 = CLI_LINE_WIDTH + 1,
                Some(s) => write_cue_string(self, s)?,
                None => self.0 += 6,
            },
            ValueKind::Bytes => match value.as_bytes() {
                Some(b) if b.len() > CLI_LINE_WIDTH * 4 => self.0 = CLI_LINE_WIDTH + 1,
                Some(b) => write_cue_bytes(self, b)?,
                None => self.0 += 5,
            },
            ValueKind::Int => match value.as_int() {
                Some(n) => write_cue_int(self, n)?,
                None => self.0 += 3,
            },
            ValueKind::Float => match value.as_float() {
                Some(n) => write_cue_float(self, n, true)?,
                None => self.0 += 5,
            },
            ValueKind::Null => self.0 += 4,
            ValueKind::Bool => self.0 += if value.as_bool() == Some(false) { 5 } else { 4 },
            ValueKind::Number => self.0 += 6,
            ValueKind::Top => self.0 += 1,
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ListLayout {
    // Fits beside the alignment flags without growing every field row.
    Inline { room: u8 },
    Braced,
    Multiline,
}

#[derive(Default)]
struct FieldLayout {
    starts_group: bool,
    attr_width: u16,
    width: usize,
    labels: usize,
    list: Option<ListLayout>,
}

// Adjacent fields align only when they have the same shorthand depth. Turn
// widths into padding in place to avoid buffering encoded field values.
fn align_fields(rows: &mut [FieldLayout]) {
    for group in rows.chunk_by_mut(|a, b| !b.starts_group && a.labels == b.labels) {
        let width = group.iter().map(|row| row.width).max().unwrap_or_default();
        let attr_width = group
            .iter()
            .map(|row| row.attr_width)
            .max()
            .unwrap_or_default();
        for row in group {
            if row.attr_width != 0 {
                row.attr_width = attr_width - row.attr_width;
            }
            let padding = width - row.width;
            row.width = match row.list {
                Some(ListLayout::Inline { room }) if padding > usize::from(room) => 0,
                _ => padding,
            };
        }
    }
}

fn element_prefers_multiline(v: &dyn ValueView) -> bool {
    match v.kind() {
        ValueKind::Struct => v.struct_len() > 0 || v.pattern_constraint_len() > 0,
        ValueKind::List => v.list_len() > 0,
        ValueKind::String => v.as_str().is_some_and(|s| s.contains('\n')),
        ValueKind::Disjunction => v.default_view().is_some_and(element_prefers_multiline),
        _ => false,
    }
}

fn collect_dedup_attrs(attrs: &[Attr]) -> Vec<&Attr> {
    let mut out: Vec<&Attr> = Vec::with_capacity(attrs.len());
    for attr in attrs {
        if !out
            .iter()
            .any(|existing| existing.dedup_key() == attr.dedup_key())
        {
            out.push(attr);
        }
    }
    out
}

fn write_attr<W: FormatWriter + ?Sized>(w: &mut W, attr: &Attr) -> Result<(), ExportError> {
    if !attr.raw.is_empty() {
        w.write_str(&attr.raw)
    } else {
        w.write_byte(b'@')?;
        w.write_str(&attr.name)?;
        w.write_byte(b'(')?;
        w.write_str(&attr.body)?;
        w.write_byte(b')')
    }
}

fn write_bound_op<W: FormatWriter + ?Sized>(w: &mut W, op: BoundOp) -> Result<(), ExportError> {
    let s = match op {
        BoundOp::Eq => "==",
        BoundOp::Ne => "!=",
        BoundOp::Lt => "<",
        BoundOp::Le => "<=",
        BoundOp::Gt => ">",
        BoundOp::Ge => ">=",
        BoundOp::Match => "=~",
        BoundOp::NotMatch => "!~",
    };
    w.write_str(s)
}

/// Render a short CUE argument for a validator diagnostic. Stop writing
/// at 256 bytes, even for a shared value whose full expansion is large.
/// This preview may be truncated and is not meant for re-evaluation.
#[cold]
pub fn diagnostic_argument(value: &dyn ValueView) -> String {
    struct Preview(String);
    impl FormatWriter for Preview {
        fn write_str(&mut self, text: &str) -> Result<(), ExportError> {
            if self.0.len().saturating_add(text.len()) > 256 {
                return Err(ExportError::Io(String::new()));
            }
            self.0.push_str(text);
            Ok(())
        }
    }
    fn write(value: &dyn ValueView, preview: &mut Preview) -> Result<(), ExportError> {
        if value.kind() == ValueKind::List {
            preview.write_str("[")?;
            for index in 0..value.list_len() {
                if index != 0 {
                    preview.write_str(",")?;
                }
                if let Some(item) = value.list_elem(index) {
                    write(item, preview)?;
                }
            }
            preview.write_str("]")
        } else if value.kind() == ValueKind::Struct {
            preview.write_str("{")?;
            let mut first = true;
            for index in 0..value.struct_len() {
                let Some((field, child)) = value.struct_field_ref(index) else {
                    continue;
                };
                if !first {
                    preview.write_str(",")?;
                }
                first = false;
                write_cue_label(preview, &field.label, field.label_kind)?;
                if field.is_optional {
                    preview.write_str("?")?;
                } else if field.is_required {
                    preview.write_str("!")?;
                }
                preview.write_str(":")?;
                write(child, preview)?;
            }
            preview.write_str("}")
        } else if value.kind() == ValueKind::Disjunction {
            for index in 0..value.disjunction_len() {
                if index != 0 {
                    preview.write_str(" | ")?;
                }
                if let Some((default, variant)) = value.disjunction_variant(index) {
                    if default {
                        preview.write_str("*")?;
                    }
                    write(variant, preview)?;
                }
            }
            Ok(())
        } else {
            let options = CueOptions::eval()
                .with_top_level_braces(true)
                .with_trailing_newline(false);
            CueExporter::new(options).export_to(value, preview)
        }
    }
    let mut preview = Preview(String::new());
    if write(value, &mut preview).is_err() {
        preview.0.push_str("...");
    }
    preview.0
}

fn write_cue_label<W: FormatWriter + ?Sized>(
    w: &mut W,
    label: &str,
    kind: LabelKind,
) -> Result<(), ExportError> {
    if is_valid_unquoted_label(label, kind) {
        w.write_str(label)
    } else {
        write_cue_string(w, label)
    }
}

fn is_valid_unquoted_label(label: &str, kind: LabelKind) -> bool {
    let mut chars = label.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    match kind {
        LabelKind::Regular => {
            if !(first.is_alphabetic() || first == '$') {
                return false;
            }
            chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        }
        LabelKind::Definition => {
            if first != '#' {
                return false;
            }
            let Some(next) = chars.next() else {
                return false;
            };
            if !(next.is_alphabetic() || next == '$') {
                return false;
            }
            chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        }
        LabelKind::Hidden => {
            if first != '_' || label.starts_with("__") || label.starts_with("_#") {
                return false;
            }
            let Some(next) = chars.next() else {
                return false;
            };
            if !(next.is_alphanumeric() || next == '$') {
                return false;
            }
            chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        }
        LabelKind::HiddenDefinition => {
            if !label.starts_with("_#") {
                return false;
            }
            let mut rest = label[2..].chars();
            let Some(next) = rest.next() else {
                return false;
            };
            if !(next.is_alphabetic() || next == '$') {
                return false;
            }
            rest.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        }
        LabelKind::Index | LabelKind::Let | LabelKind::Alias => false,
    }
}

fn can_use_cue_multiline(s: &str) -> bool {
    if !s.contains('\n') {
        return false;
    }
    !s.chars().any(|ch| {
        (ch.is_control() && ch != '\n' && ch != '\t')
            || matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}' | '\u{007f}')
    })
}

fn required_hash_count(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut max_hashes = 0usize;
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
            i += 3;
            while i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            let mut hashes = 0usize;
            while i < bytes.len() && bytes[i] == b'#' {
                hashes += 1;
                i += 1;
            }
            max_hashes = max_hashes.max(hashes + 1);
        } else {
            i += 1;
        }
    }
    max_hashes
}

fn write_cue_string<W: FormatWriter + ?Sized>(w: &mut W, s: &str) -> Result<(), ExportError> {
    w.write_byte(b'"')?;
    write_cue_string_body(w, s, false, 0)?;
    w.write_byte(b'"')
}

fn write_cue_string_body<W: FormatWriter + ?Sized>(
    w: &mut W,
    s: &str,
    multiline: bool,
    hash_count: usize,
) -> Result<(), ExportError> {
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        let esc = match ch {
            '"' if !multiline => Some("\""),
            '\\' => Some("\\"),
            '\x07' => Some("a"),
            '\x08' => Some("b"),
            '\x0c' => Some("f"),
            '\n' if !multiline => Some("n"),
            '\r' => Some("r"),
            '\t' if !multiline => Some("t"),
            '\x0b' => Some("v"),
            _ if ch == '\t' && multiline => continue,
            _ if ch.is_control()
                || matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}' | '\u{007f}') =>
            {
                if start < idx {
                    w.write_str(&s[start..idx])?;
                }
                write_escape_prefix(w, hash_count)?;
                let code = ch as u32;
                if code <= 0xffff {
                    w.write_fmt(format_args!("u{code:04x}"))?;
                } else {
                    w.write_fmt(format_args!("U{code:08x}"))?;
                }
                start = idx + ch.len_utf8();
                continue;
            }
            _ => continue,
        };

        if let Some(code) = esc {
            if start < idx {
                w.write_str(&s[start..idx])?;
            }
            write_escape_prefix(w, hash_count)?;
            w.write_str(code)?;
            start = idx + ch.len_utf8();
        }
    }

    if start < s.len() {
        w.write_str(&s[start..])?;
    }
    Ok(())
}

#[inline]
fn write_escape_prefix<W: FormatWriter + ?Sized>(
    w: &mut W,
    hash_count: usize,
) -> Result<(), ExportError> {
    w.write_byte(b'\\')?;
    for _ in 0..hash_count {
        w.write_byte(b'#')?;
    }
    Ok(())
}

fn write_cue_bytes<W: FormatWriter + ?Sized>(w: &mut W, bytes: &[u8]) -> Result<(), ExportError> {
    w.write_byte(b'\'')?;
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\'' => w.write_str("\\'")?,
                '\\' => w.write_str("\\\\")?,
                '\x07' => w.write_str("\\a")?,
                '\x08' => w.write_str("\\b")?,
                '\x0c' => w.write_str("\\f")?,
                '\n' => w.write_str("\\n")?,
                '\r' => w.write_str("\\r")?,
                '\t' => w.write_str("\\t")?,
                '\x0b' => w.write_str("\\v")?,
                c if (c as u32) < 0x20 || c == '\x7f' => {
                    let b = c as u8;
                    let esc = [
                        b'\\',
                        b'x',
                        HEX_LOWER[(b >> 4) as usize],
                        HEX_LOWER[(b & 0x0f) as usize],
                    ];
                    w.write_bytes_raw(&esc)?;
                }
                c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                    w.write_fmt(format_args!("\\u{:04x}", c as u32))?;
                }
                c => {
                    let mut utf8_buf = [0u8; 4];
                    let encoded = c.encode_utf8(&mut utf8_buf);
                    w.write_str(encoded)?;
                }
            }
        }
        for &b in chunk.invalid() {
            let esc = [
                b'\\',
                b'x',
                HEX_LOWER[(b >> 4) as usize],
                HEX_LOWER[(b & 0x0f) as usize],
            ];
            w.write_bytes_raw(&esc)?;
        }
    }
    w.write_byte(b'\'')
}

fn write_single_line_comment<W: FormatWriter + ?Sized>(
    w: &mut W,
    msg: &str,
) -> Result<(), ExportError> {
    for ch in msg.chars() {
        match ch {
            '\n' | '\r' => w.write_byte(b' ')?,
            c => {
                let mut utf8_buf = [0u8; 4];
                w.write_str(c.encode_utf8(&mut utf8_buf))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rscue_core::{BottomKind, MaterializedStruct, MaterializedValue};

    #[test]
    fn cue_label_and_hash_multiline_rules() {
        assert!(is_valid_unquoted_label("foo", LabelKind::Regular));
        assert!(is_valid_unquoted_label("$env", LabelKind::Regular));
        assert!(!is_valid_unquoted_label("_hidden", LabelKind::Regular));
        assert!(!is_valid_unquoted_label("#Def", LabelKind::Regular));
        assert!(is_valid_unquoted_label("#Def", LabelKind::Definition));
        assert!(is_valid_unquoted_label("_h1", LabelKind::Hidden));
        assert!(!is_valid_unquoted_label("__reserved", LabelKind::Hidden));
        assert!(is_valid_unquoted_label(
            "_#HDef",
            LabelKind::HiddenDefinition
        ));

        assert_eq!(required_hash_count("hello\nworld"), 0);
        assert_eq!(required_hash_count("a\n\"\"\"\nb"), 1);
        assert_eq!(required_hash_count("a\n\"\"\"#\nb"), 2);

        let err_val = MaterializedValue::bottom(BottomKind::Conflict, "conflict");
        let without_comment = CueExporter::new(
            CueOptions::eval()
                .with_bottom_comments(false)
                .with_trailing_newline(false),
        )
        .export_to_string(&err_val)
        .unwrap();
        assert_eq!(without_comment, "_|_");

        let empty_root = MaterializedValue::Struct(MaterializedStruct::new());
        assert_eq!(
            CueExporter::eval().export_to_string(&empty_root).unwrap(),
            "{}\n"
        );
    }
}
