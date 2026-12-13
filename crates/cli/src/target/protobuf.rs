//! Schema-directed protobuf JSON decoding. Decode before unification so
//! ordinary CUE constraints still apply to the resulting numbers and bytes.
use std::path::Path;

use base64::{
    DecodeError, Engine, alphabet,
    engine::general_purpose::{self, GeneralPurpose},
};
use rscue_core::{
    CueNumber, MaterializedList, MaterializedStruct, MaterializedValue as Value, ValueKind as Kind,
    ValueView, diag, parse_cue_number,
};
use rscue_stdlib::helpers::materialize_view;

use super::{CliError, OriginalInput, origins};
use crate::error::display_path;
use rscue_core::Span;
use rscue_evaluator::{CompiledSchema, SchemaInspection, SchemaSession};

/// Reuse the schema graph for the whole feed. Most records only need
/// the schema itself. A map pattern or open list needs the actual field
/// names and indexes before the evaluator can specialize the constraints.
pub(super) struct Decoder<'a> {
    pub compiled: CompiledSchema<'a>,
    root: SchemaInspection,
}

impl<'a> Decoder<'a> {
    pub fn new(compiled: CompiledSchema<'a>) -> Result<Self, CliError> {
        let root = compiled.with_session(|s| s.inspect(&Value::Top, Span::dummy()))?;
        Ok(Self { compiled, root })
    }
    pub fn records(&self) -> Records<'_, 'a> {
        Records {
            decoder: self,
            session: None,
            recent: Vec::new(),
        }
    }
}

/// Keep only the two most recent shapes for an unbounded stream. This
/// covers alternating records without retaining every map key ever seen.
/// The inspection session and its HIR are lazy for fixed schemas.
pub(super) struct Records<'d, 'a> {
    decoder: &'d Decoder<'a>,
    session: Option<SchemaSession<'d, 'a>>,
    recent: Vec<(Value, SchemaInspection)>,
}

fn at<'a>(root: &'a dyn ValueView, prefix: &str) -> Option<&'a dyn ValueView> {
    origins::segments(prefix).try_fold(root, |v, name| {
        if let Ok(i) = name.parse() {
            v.list_elem(i)
        } else if name.starts_with('"') {
            v.lookup_field(&serde_json::from_str::<String>(name).ok()?)
        } else {
            v.lookup_field(name)
        }
    })
}

fn needs_shape(schema: &dyn ValueView, data: &Value) -> bool {
    match data {
        Value::Struct(fields) => {
            schema.pattern_constraint_len() > 0
                || fields.fields.iter().any(|(key, (_, v))| {
                    schema
                        .lookup_field(key)
                        .is_some_and(|child| needs_shape(child, v))
                })
        }
        Value::List(list) => {
            schema.list_is_open()
                || list.elements.iter().enumerate().any(|(i, v)| {
                    schema
                        .list_elem(i)
                        .is_some_and(|child| needs_shape(child, v))
                })
        }
        _ => false,
    }
}

// Unify only container structure. A concrete scalar would constrain
// itself before we know whether its wire representation needs decoding.
fn shape(data: &Value, schema: Option<&dyn ValueView>) -> Value {
    match data {
        Value::Struct(fields) => {
            let mut result = MaterializedStruct::new();
            for (key, (_, child)) in &fields.fields {
                let known = schema.and_then(|s| s.lookup_field(key));
                // Leave the declared presence alone. Only a key covered
                // by a pattern needs a scalar placeholder.
                if matches!(child, Value::List(_) | Value::Struct(_))
                    || schema.is_some_and(|s| s.pattern_constraint_len() > 0)
                {
                    result = result.with_field(key, shape(child, known));
                }
            }
            Value::Struct(result)
        }
        Value::List(list) => Value::List(MaterializedList::closed(
            list.elements
                .iter()
                .enumerate()
                .map(|(i, v)| shape(v, schema.and_then(|s| element(s, i))))
                .collect(),
        )),
        _ => Value::Top,
    }
}

// The path comes from Placement::records. Only --list generates an
// unquoted integer segment, always at the end. Its schema is the open
// element type, regardless of this record's position in the stream.
fn destination<'a, 'b>(
    root: &'a dyn ValueView,
    prefix: &'b str,
) -> Option<(&'a dyn ValueView, std::borrow::Cow<'b, str>, bool)> {
    let (parent, last) = prefix.rsplit_once('.').unwrap_or(("", prefix));
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        let list = at(root, parent)?;
        if !list.list_is_open() {
            return None;
        }
        let mut path = parent.to_owned();
        diag::push_relative_path(&mut path, &list.list_len().to_string());
        Some((list.list_open_elem()?, path.into(), true))
    } else {
        Some((at(root, prefix)?, prefix.into(), false))
    }
}

fn within(path: &str, mut input: Value) -> Value {
    let segments = origins::segments(path).collect::<Vec<_>>();
    for part in segments.into_iter().rev() {
        if let Ok(index) = part.parse::<usize>() {
            let mut list = vec![Value::Top; index];
            list.push(input);
            input = Value::List(MaterializedList::closed(list));
        } else {
            let name = serde_json::from_str::<String>(part).unwrap_or_else(|_| part.to_owned());
            input = Value::Struct(MaterializedStruct::new().with_field(name, input));
        }
    }
    input
}

impl Records<'_, '_> {
    pub fn decode(
        &mut self,
        value: &mut Value,
        path: &Path,
        doc: usize,
        original: Option<&OriginalInput>,
        prefix: &str,
    ) -> Result<(), CliError> {
        let Some((selected, target, open_element)) = destination(self.decoder.root.root(), prefix)
        else {
            return Ok(());
        };
        let mut relative = String::new();
        let (source_schema, schema) = if open_element || needs_shape(selected, value) {
            let hit = self.recent.iter().rposition(|(input, specialized)| {
                at(specialized.root(), &target)
                    .is_some_and(|view| within(&target, shape(value, Some(view))) == *input)
            });
            if let Some(index) = hit {
                self.recent[index..].rotate_left(1);
            } else {
                // The first pass instantiates containers. This can reveal
                // additional map patterns inside lists or other maps. Fill
                // those keys in the same session before converting scalars.
                let initial = within(&target, shape(value, Some(selected)));
                let session = self
                    .session
                    .get_or_insert_with(|| self.decoder.compiled.session());
                let first = session.inspect(&initial, Span::dummy());
                let filled =
                    at(first.root(), &target).map(|view| within(&target, shape(value, Some(view))));
                let pair = if let Some(filled) = filled.filter(|shape| *shape != initial) {
                    let result = session.inspect(&filled, Span::dummy());
                    (filled, result)
                } else {
                    (initial, first)
                };
                if self.recent.len() == 2 {
                    self.recent.remove(0);
                }
                self.recent.push(pair);
            }
            let (_, view) = self
                .recent
                .last()
                .expect("a cached or newly inspected shape");
            match at(view.root(), &target) {
                Some(v) => (view, v),
                None => (&self.decoder.root, selected),
            }
        } else {
            (&self.decoder.root, selected)
        };
        rewrite(source_schema, schema, value, &mut relative).map_err(|message| {
            let mut label = prefix.to_owned();
            diag::push_relative_path(&mut label, &relative);
            if !label.is_empty() {
                label.push_str(": ");
            }
            let (line, column) = original
                .and_then(|source| {
                    let locations = rscue_stdlib::yaml::source_locations(&source.source).ok()?;
                    let offset = locations.get(doc)?.get(&relative)?.value;
                    Some(rscue_loader::syntax::line_column(&source.source, offset))
                })
                .unwrap_or((doc + 1, 1));
            CliError::Plain(format!(
                "{label}{message}:\n    {}:{line}:{column}",
                display_path(path)
            ))
        })
    }
}

fn element(schema: &dyn ValueView, i: usize) -> Option<&dyn ValueView> {
    schema.list_elem(i).or_else(|| schema.list_open_elem())
}

fn rewrite(
    source: &SchemaInspection,
    schema: &dyn ValueView,
    data: &mut Value,
    path: &mut String,
) -> Result<(), String> {
    let length = path.len();
    match data {
        Value::Struct(object) => {
            for i in 0..schema.struct_len() {
                let Some((info, shape)) = schema.struct_field_ref(i) else {
                    continue;
                };
                if info.is_exported_data()
                    && !info.is_required
                    && let Some((_, child)) = object.fields.get_mut(&info.label)
                {
                    diag::push_field(path, &info.label);
                    rewrite(source, shape, child, path)?;
                    path.truncate(length);
                }
            }
        }
        Value::List(items) => {
            for (i, child) in items.elements.iter_mut().enumerate() {
                if let Some(shape) = element(schema, i) {
                    diag::push_relative_path(path, &i.to_string());
                    rewrite(source, shape, child, path)?;
                    path.truncate(length);
                }
            }
        }
        Value::Null => {
            let default = schema.default_view().unwrap_or(schema);
            if !nullable(schema) {
                *data = if default.is_concrete() {
                    materialize_view(default).map_err(|e| e.to_string())?
                } else {
                    match kind(schema) {
                        Kind::String => Value::string(""),
                        Kind::Bytes => Value::bytes([]),
                        Kind::Bool => Value::bool(false),
                        Kind::Int | Kind::Float | Kind::Number => Value::int(0),
                        Kind::Struct => Value::Struct(MaterializedStruct::new()),
                        Kind::List => Value::List(MaterializedList::closed(Vec::new())),
                        _ => return Ok(()),
                    }
                };
            }
        }
        Value::String(Some(text)) => match kind(schema) {
            Kind::Int | Kind::Float | Kind::Number => {
                // A non-number remains a string. Unification then reports the
                // ordinary type conflict at the original data and schema spans.
                if let Ok(number) = parse_cue_number(text) {
                    *data = match number {
                        CueNumber::Int(i) => Value::Int(Some(i)),
                        CueNumber::Float(f) => Value::Float(Some(f)),
                    };
                } else if let Some(id) = source.integer_symbol(schema, text)
                    && id.to_i64().is_some()
                {
                    *data = Value::Int(Some(id.clone()));
                }
            }
            Kind::Bytes => *data = Value::bytes(bytes(text)?),
            _ => {}
        },
        Value::Int(Some(n)) if kind(schema) == Kind::String => {
            // Only an integer literal is an enum index. A leading minus
            // is a unary operator in CUE and remains a numeric expression.
            if n.is_negative() {
                return Ok(());
            }
            if n.to_i64().is_none() {
                return Err(format!("invalid enum index: {n}: greater than max int64"));
            }
            if schema.disjunction_len() == 0 || source.is_direct_disjunction(schema) {
                for branch in alternatives(schema) {
                    if branch
                        .lookup_field("#enumValue")
                        .and_then(ValueView::as_int)
                        == Some(n)
                    {
                        let name = branch
                            .as_str()
                            .ok_or("invalid string enum: non-concrete value string")?;
                        *data = Value::string(name);
                        return Ok(());
                    }
                }
            }
            return Err(format!("could not locate integer enum value {n}"));
        }
        _ => {}
    }
    Ok(())
}

fn alternatives(schema: &dyn ValueView) -> impl Iterator<Item = &dyn ValueView> {
    let count = schema.disjunction_len();
    (0..count)
        .filter_map(move |i| schema.disjunction_variant(i).map(|(_, v)| v))
        .chain((count == 0).then_some(schema))
}

fn nullable(schema: &dyn ValueView) -> bool {
    alternatives(schema).any(|v| matches!(v.kind(), Kind::Null | Kind::Top))
}

// Only apply a conversion shared by every branch. For example, an int
// encoded as a string can already be a valid value of int | string.
fn kind(schema: &dyn ValueView) -> Kind {
    let classify = |v: &dyn ValueView| match v.kind() {
        Kind::Validator => v.validator().map_or(Kind::Top, |c| c.expected_kind()),
        Kind::Bound => v.bound_info().map_or(Kind::Top, |(_, rhs)| rhs.kind()),
        other => other,
    };
    alternatives(schema)
        .map(classify)
        .reduce(|a, b| match (a, b) {
            (Kind::Number | Kind::Int | Kind::Float, Kind::Number | Kind::Int | Kind::Float) => {
                Kind::Number
            }
            _ if a == b => a,
            _ => Kind::Top,
        })
        .unwrap_or(Kind::Top)
}

fn bytes(text: &str) -> Result<Vec<u8>, String> {
    // Like Go's non-strict StandardEncoding and URLEncoding, permit
    // nonzero unused bits in the last symbol, with or without padding.
    const STANDARD: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        general_purpose::PAD.with_decode_allow_trailing_bits(true),
    );
    const RAW: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        general_purpose::NO_PAD.with_decode_allow_trailing_bits(true),
    );
    const URL: GeneralPurpose = GeneralPurpose::new(
        &alphabet::URL_SAFE,
        general_purpose::PAD.with_decode_allow_trailing_bits(true),
    );
    const URL_RAW: GeneralPurpose = GeneralPurpose::new(
        &alphabet::URL_SAFE,
        general_purpose::NO_PAD.with_decode_allow_trailing_bits(true),
    );
    let decoded;
    let input = if text.contains(['\n', '\r']) {
        decoded = text.replace(['\n', '\r'], "");
        &decoded
    } else {
        text
    };
    let engine = match (input.contains(['-', '_']), input.ends_with('=')) {
        (false, true) => &STANDARD,
        (false, false) => &RAW,
        (true, true) => &URL,
        (true, false) => &URL_RAW,
    };
    engine.decode(input).map_err(|error| {
        let at = match error {
            DecodeError::InvalidByte(i, _) | DecodeError::InvalidLastSymbol(i, _) => i,
            DecodeError::InvalidLength(n) => n / 4 * 4,
            DecodeError::InvalidPadding => input.len().saturating_sub(1),
        };
        format!("failed to decode base64: illegal base64 data at input byte {at}")
    })
}
