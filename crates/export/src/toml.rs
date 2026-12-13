//! TOML encoding shared by the CLI and encoding/toml.Marshal.
use std::borrow::Cow;

use num_traits::ToPrimitive;
use rscue_core::{FieldInfo, ValueKind, ValueView, ValueViewExt};

use crate::common::{
    bottom_error, check_non_optional_bottoms, incomplete_error, resolve_concrete_view,
    with_stack_space, write_cue_int,
};
use crate::error::{PathNode, format_path};
use crate::{ExportError, ExportFormat, Exporter, FormatWriter, TomlOptions};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TomlExporter;

type Result<T = ()> = std::result::Result<T, ExportError>;
type Field<'a> = (Cow<'a, FieldInfo>, &'a dyn ValueView);

impl Exporter for TomlExporter {
    type Options = TomlOptions;

    fn options(&self) -> &Self::Options {
        &TomlOptions
    }

    fn export_to<V: ValueView + ?Sized, W: FormatWriter + ?Sized>(
        &self,
        value: &V,
        writer: &mut W,
    ) -> Result {
        match value.kind() {
            ValueKind::Struct => table(value, writer, None, &mut String::new(), &mut false),
            ValueKind::Disjunction => self.export_to(
                value
                    .default_view()
                    .ok_or_else(|| ExportError::AmbiguousDisjunction {
                        path: String::new(),
                    })?,
                writer,
            ),
            ValueKind::Bottom => Err(bottom_error(value, None)),
            _ if !value.is_concrete() => Err(incomplete_error(value, None)),
            kind => Err(unsupported(kind, None)),
        }
    }
}

fn unsupported(kind: ValueKind, path: Option<&PathNode<'_>>) -> ExportError {
    ExportError::UnsupportedValue {
        format: ExportFormat::Toml,
        path: format_path(path),
        kind,
    }
}

fn quote<W: FormatWriter + ?Sized>(s: &str, w: &mut W) -> Result {
    if s.bytes().any(|b| b == b'\'' || b < 0x20 || b == 0x7f) {
        let escaped = serde_json::to_string(s).map_err(|e| ExportError::Io(e.to_string()))?;
        return w.write_str(&escaped.replace('\x7f', "\\u007f"));
    }
    w.write_byte(b'\'')?;
    w.write_str(s)?;
    w.write_byte(b'\'')
}

fn key<W: FormatWriter + ?Sized>(name: &str, w: &mut W) -> Result {
    if !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        w.write_str(name)
    } else {
        quote(name, w)
    }
}

fn fields<'a, V: ValueView + ?Sized>(
    v: &'a V,
    path: Option<&PathNode<'_>>,
) -> Result<Vec<Field<'a>>> {
    crate::common::check_field_set(v, path)?;
    let mut entries = Vec::with_capacity(v.struct_len());
    for i in 0..v.struct_len() {
        let Some((info, child)) = v.struct_field_ref(i) else {
            continue;
        };
        let here = PathNode::field(path, &info.label);
        if !info.is_exported_data() {
            if !info.is_optional {
                check_non_optional_bottoms(child, Some(&here))?;
            }
            continue;
        }
        if info.is_required {
            return Err(ExportError::RequiredField {
                path: format_path(Some(&here)),
            });
        }
        let child = resolve_concrete_view(child, Some(&here))?;
        if child.kind() != ValueKind::Null {
            entries.push((info, child));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.label.cmp(&b.0.label));
    Ok(entries)
}

fn array_of_tables(v: &dyn ValueView) -> bool {
    v.kind() == ValueKind::List
        && v.list_len() != 0
        && v.iter_list().all(|item| {
            let mut item = item;
            while let Some(default) = item.default_view() {
                item = default;
            }
            item.kind() == ValueKind::Struct
        })
}

/// Print primitive values before any child table so they remain in scope.
/// Keep one mutable header prefix, independent of the diagnostic path (which
/// includes array indices). A run of empty parent headers needs no blank lines.
fn table<V: ValueView + ?Sized, W: FormatWriter + ?Sized>(
    v: &V,
    w: &mut W,
    path: Option<&PathNode<'_>>,
    prefix: &mut String,
    separate: &mut bool,
) -> Result {
    let mut children = Vec::new();
    for (info, value) in fields(v, path)? {
        let repeated = array_of_tables(value);
        if value.kind() == ValueKind::Struct || repeated {
            children.push((info, value, repeated));
            continue;
        }
        key(&info.label, w)?;
        w.write_str(" = ")?;
        inline(value, w, Some(&PathNode::field(path, &info.label)))?;
        w.write_byte(b'\n')?;
        *separate = true;
    }
    let start = prefix.len();
    for (info, child, repeated) in children {
        if start != 0 {
            prefix.push('.');
        }
        key(&info.label, prefix)?;
        let here = PathNode::field(path, &info.label);
        let count = if repeated { child.list_len() } else { 1 };
        for i in 0..count {
            if *separate {
                w.write_byte(b'\n')?;
            }
            *separate = false;
            w.write_str(if repeated { "[[" } else { "[" })?;
            w.write_str(prefix)?;
            w.write_str(if repeated { "]]\n" } else { "]\n" })?;
            if repeated {
                let index = PathNode::index(Some(&here), i);
                let item = child
                    .list_elem(i)
                    .ok_or_else(|| incomplete_error(child, Some(&index)))?;
                let item = resolve_concrete_view(item, Some(&index))?;
                with_stack_space(|| table(item, w, Some(&index), prefix, separate))?;
            } else {
                with_stack_space(|| table(child, w, Some(&here), prefix, separate))?;
            }
        }
        prefix.truncate(start);
    }
    Ok(())
}

fn inline<W: FormatWriter + ?Sized>(
    v: &dyn ValueView,
    w: &mut W,
    path: Option<&PathNode<'_>>,
) -> Result {
    let v = resolve_concrete_view(v, path)?;
    let missing = || incomplete_error(v, path);
    match v.kind() {
        ValueKind::String => quote(v.as_str().ok_or_else(missing)?, w),
        ValueKind::Bool => w.write_str(if v.as_bool().ok_or_else(missing)? {
            "true"
        } else {
            "false"
        }),
        ValueKind::Int => {
            let i = v.as_int().ok_or_else(missing)?;
            if i.to_i64().is_some() {
                write_cue_int(w, i)
            } else {
                // TOML integers are signed 64-bit. CUE encodes larger values as text.
                w.write_fmt(format_args!("'{i}'"))
            }
        }
        ValueKind::Float => {
            let f = v.as_float().ok_or_else(missing)?.as_bigdecimal();
            if let Some(n) = f.to_f64().filter(|n| n.is_finite()) {
                w.write_fmt(format_args!("{n}"))?;
                if n.fract() == 0.0 {
                    w.write_str(".0")?;
                }
                Ok(())
            } else {
                w.write_fmt(format_args!("'{f:e}'"))
            }
        }
        ValueKind::Bytes => {
            w.write_byte(b'[')?;
            for (i, b) in v.as_bytes().ok_or_else(missing)?.iter().enumerate() {
                if i != 0 {
                    w.write_str(", ")?;
                }
                w.write_fmt(format_args!("{b}"))?;
            }
            w.write_byte(b']')
        }
        ValueKind::List => {
            w.write_byte(b'[')?;
            for (i, item) in v.iter_list().enumerate() {
                if i != 0 {
                    w.write_str(", ")?;
                }
                with_stack_space(|| inline(item, w, Some(&PathNode::index(path, i))))?;
            }
            w.write_byte(b']')
        }
        ValueKind::Struct => {
            w.write_byte(b'{')?;
            for (i, (info, child)) in fields(v, path)?.into_iter().enumerate() {
                if i != 0 {
                    w.write_str(", ")?;
                }
                key(&info.label, w)?;
                w.write_str(" = ")?;
                with_stack_space(|| inline(child, w, Some(&PathNode::field(path, &info.label))))?;
            }
            w.write_byte(b'}')
        }
        ValueKind::Null => Err(unsupported(ValueKind::Null, path)),
        _ => Err(missing()),
    }
}
