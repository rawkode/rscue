//! CUE's `@yaml(,tag="...")` metadata and YAML tag URI escaping.
use crate::{ExportError, FormatWriter};
use rscue_core::attributes::split_attribute_arguments;
use rscue_core::literal::unquote_any_bytes;
use rscue_core::{Attr, BottomKind, ValueKind, ValueView};

fn error(attr: &Attr, message: String) -> ExportError {
    ExportError::Bottom {
        path: String::new(),
        kind: BottomKind::EvalError,
        message: format!("yaml: {message}"),
        span: attr.span,
    }
}

// The first argument is reserved for a field name. An empty tag has
// no effect. Independent declarations must agree on a single tag.
pub(super) fn extract(attrs: &[Attr]) -> Result<Option<String>, ExportError> {
    let mut selected = None;
    for attr in attrs.iter().filter(|a| a.name == "yaml") {
        let Some(raw) = split_attribute_arguments(&attr.body)
            .into_iter()
            .skip(1)
            .filter_map(|arg| arg.split_once('='))
            .find_map(|(key, val)| (key.trim() == "tag").then(|| val.trim()))
        else {
            continue;
        };
        let value = if raw.trim_start_matches('#').starts_with(['"', '\'']) {
            let (_, bytes) = unquote_any_bytes(raw).map_err(|e| error(attr, e.to_string()))?;
            String::from_utf8(bytes).map_err(|e| error(attr, e.to_string()))?
        } else {
            raw.to_owned()
        };
        if value.is_empty() {
            continue;
        }
        if let Some(prev) = &selected
            && *prev != value
        {
            return Err(error(
                attr,
                format!("conflicting tags {prev:?} and {value:?}"),
            ));
        }
        selected = Some(value);
    }
    Ok(selected)
}

const STANDARD: &str = "tag:yaml.org,2002:";

pub(super) enum Action<'a> {
    Implicit,
    Quoted,
    Explicit(&'a str),
}

pub(super) fn action<'a, V: ValueView + ?Sized>(value: &V, tag: &'a str) -> Action<'a> {
    let Some(name) = tag
        .strip_prefix("!!")
        .or_else(|| tag.strip_prefix(STANDARD))
    else {
        return Action::Explicit(tag);
    };
    use ValueKind::*;
    match (value.kind(), name) {
        (Struct, "map")
        | (List, "seq")
        | (Null, "null")
        | (Bool, "bool")
        | (Int, "int")
        | (Float, "float")
        | (String | Bytes, "str") => Action::Implicit,
        (Null | Bool | Float | Int, "str") => Action::Quoted,
        // A scalar whose plain representation already resolves to the
        // requested type needs no explicit tag in the YAML stream.
        (String, "int")
            if value
                .as_str()
                .is_some_and(|s| rscue_core::parse_cue_int(s).is_ok()) =>
        {
            Action::Implicit
        }
        (String, "float")
            if value.as_str().is_some_and(|s| {
                s.contains(['.', 'e', 'E']) && rscue_core::parse_cue_float(s).is_ok()
            }) =>
        {
            Action::Implicit
        }
        (String, "bool")
            if matches!(
                value.as_str(),
                Some("true" | "True" | "TRUE" | "false" | "False" | "FALSE")
            ) =>
        {
            Action::Implicit
        }
        _ => Action::Explicit(tag),
    }
}

pub(super) fn write<W: FormatWriter + ?Sized>(w: &mut W, tag: &str) -> Result<(), ExportError> {
    let (prefix, body, suffix) = if let Some(name) = tag
        .strip_prefix("!!")
        .or_else(|| tag.strip_prefix(STANDARD))
    {
        ("!!", name, "")
    } else if let Some(name) = tag.strip_prefix('!') {
        ("!", name, "")
    } else {
        ("!<", tag, ">")
    };
    w.write_str(prefix)?;
    // Only the handle may contain '!'. Escape unsafe bytes as %HH,
    // including spaces, newlines and literal percent signs.
    for byte in body.bytes() {
        if byte.is_ascii_alphanumeric() || b"-;/?:@&=+$,_.~*'()[]".contains(&byte) {
            w.write_byte(byte)?;
        } else {
            w.write_fmt(format_args!("%{byte:02X}"))?;
        }
    }
    w.write_str(suffix)
}
