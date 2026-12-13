//! Error annotations for CUE diagnostic output. Normal serialization stays strict.
use rscue_core::{BottomInfo, BottomKind, ValueKind, ValueView};

use super::{
    CueExporter, CueOptions, ExportError, FormatWriter, PathNode, write_single_line_comment,
};
use crate::error::format_path_indices;

impl CueExporter {
    /// Render invalid values as CUE bottom literals with diagnostic comments.
    /// In concrete mode this also applies to unresolved values and missing fields.
    pub const fn with_inline_errors(mut self, enabled: bool) -> Self {
        self.inline_errors = enabled;
        self
    }

    /// Whether evaluation errors will be printed in the rendered document.
    pub const fn inline_errors(&self) -> bool {
        self.inline_errors
    }

    pub(super) fn invalid_leaf<V: ValueView + ?Sized>(&self, value: &V) -> bool {
        match value.kind() {
            ValueKind::Struct | ValueKind::List => false,
            ValueKind::Bottom => {
                self.options.concrete_only
                    || !value
                        .bottom_info()
                        .is_some_and(|info| info.kind.is_unresolved())
            }
            ValueKind::Disjunction
                if self.options.resolve_defaults || self.options.concrete_only =>
            {
                match value.default_view() {
                    Some(default) => self.invalid_leaf(default),
                    None => self.options.concrete_only,
                }
            }
            _ => self.options.concrete_only && !value.is_concrete(),
        }
    }

    pub(super) fn needs_error_line(&self, value: &dyn ValueView) -> bool {
        if value.kind() == ValueKind::Struct {
            return value.pending_fields().is_some()
                || (0..value.struct_len()).any(|i| {
                    value.struct_field_ref(i).is_some_and(|(f, v)| {
                        self.should_include_field(&f) && (f.is_required || self.invalid_leaf(v))
                    })
                });
        }
        self.invalid_leaf(value)
    }

    pub(super) fn write_error_comment<V: ValueView + ?Sized, W: FormatWriter + ?Sized>(
        &self,
        value: &V,
        w: &mut W,
        path: Option<&PathNode<'_>>,
    ) -> Result<(), ExportError> {
        if let Some(bottom) = value.bottom_info() {
            return write_bottom_comment(w, path, &bottom);
        }
        if let Some(default) = value.default_view() {
            return self.write_error_comment(default, w, path);
        }
        let mut message = String::from("incomplete value ");
        Self::new(CueOptions::eval().with_bottom_comments(false)).write_value(
            value,
            &mut message,
            0,
            None,
            false,
            false,
            false,
            false,
        )?;
        write_comment(w, path, &message)
    }
}

pub(super) fn write_bottom_comment<W: FormatWriter + ?Sized>(
    w: &mut W,
    path: Option<&PathNode<'_>>,
    error: &BottomInfo<'_>,
) -> Result<(), ExportError> {
    let mut full = if error.kind == BottomKind::UserError {
        String::new()
    } else {
        format_path_indices(path, true, !error.kind.is_unresolved())
    };
    if let Some(group) = error.group {
        rscue_core::diag::push_relative_path(&mut full, &group.path);
        let n = group.causes.len();
        let message = if group.disjunction {
            format!("{n} errors in empty disjunction: (and {n} more errors)")
        } else {
            format!(
                "{} (and {} more errors)",
                error.message,
                n.saturating_sub(1)
            )
        };
        return comment(w, &full, &message);
    }
    if let Some(relative) = error.relative_path {
        rscue_core::diag::push_relative_path(&mut full, relative);
    }
    let message = if error.kind == BottomKind::NotAllowedField && !full.is_empty() {
        "field not allowed"
    } else {
        &error.message
    };
    comment(w, &full, message)
}

pub(super) fn write_comment<W: FormatWriter + ?Sized>(
    w: &mut W,
    path: Option<&PathNode<'_>>,
    message: &str,
) -> Result<(), ExportError> {
    comment(w, &format_path_indices(path, true, false), message)
}

fn comment<W: FormatWriter + ?Sized>(
    w: &mut W,
    path: &str,
    message: &str,
) -> Result<(), ExportError> {
    w.write_str(" // ")?;
    if !path.is_empty() {
        write_single_line_comment(w, path)?;
        w.write_str(": ")?;
    }
    write_single_line_comment(w, message)
}
