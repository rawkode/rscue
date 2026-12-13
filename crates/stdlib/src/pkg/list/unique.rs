//! Duplicate detection must agree with CUE equality, including numeric
//! equivalence across types and structs with different field order.
use std::hash::{Hash, Hasher};

use rscue_core::{CueFloat, ValidatorError, ValueKind, ValueView};
use rustc_hash::{FxHashMap, FxHasher};

use crate::helpers::{regular_values_equal, unwrap_default};

type Duplicate = Option<(usize, usize)>;

/// CUE reports the first definite duplicate in (i, j) order. If all
/// matches can still change, it defers the last pair in that same order.
pub(super) fn duplicate(values: &[&dyn ValueView]) -> Result<Duplicate, ValidatorError> {
    if values.len() <= 8 {
        return pairwise(values);
    }

    let mut seen = FxHashMap::with_capacity_and_hasher(values.len(), Default::default());
    let mut definite: Duplicate = None;
    let mut pending: Duplicate = None;
    for (j, &value) in values.iter().enumerate() {
        let Some(key) = fingerprint(value, 0) else {
            return pairwise(values);
        };
        // A final j needs the earliest matching i. For a provisional j,
        // the most recent matching i produces the last pair.
        let (first, last) = seen.entry(key).or_insert((j, j));
        if *first == j {
            continue;
        }
        if !regular_values_equal(values[*first], value)? {
            // Hash collisions must never produce a false positive.
            return pairwise(values);
        }
        if is_final(value) {
            let pair = (*first, j);
            if *first == 0 {
                return Ok(Some(pair));
            }
            definite = Some(definite.map_or(pair, |old| old.min(pair)));
        } else {
            let pair = (*last, j);
            pending = Some(pending.map_or(pair, |old| old.max(pair)));
        }
        *last = j;
    }
    Ok(definite.or(pending))
}

fn pairwise(values: &[&dyn ValueView]) -> Result<Duplicate, ValidatorError> {
    let mut pending = None;
    for (i, &x) in values.iter().enumerate() {
        for (j, &y) in values.iter().enumerate().skip(i + 1) {
            if regular_values_equal(x, y)? {
                if is_final(y) {
                    return Ok(Some((i, j)));
                }
                pending = Some((i, j));
            }
        }
    }
    Ok(pending)
}

/// Finality applies to the later element before selecting any default.
/// Closing a struct does not by itself close nested structs.
pub(super) fn is_final(value: &dyn ValueView) -> bool {
    match value.kind() {
        ValueKind::Struct => {
            value.has_close_constraint()
                && !value.struct_has_pending_fields()
                && (0..value.struct_len()).all(|i| {
                    value.struct_field_ref(i).is_some_and(|(field, child)| {
                        !field.label_kind.is_regular()
                            || (!field.is_optional && !field.is_required && is_final(child))
                    })
                })
        }
        ValueKind::List => {
            value.has_close_constraint()
                && (0..value.list_len()).all(|i| value.list_elem(i).is_some_and(is_final))
        }
        _ => value.is_concrete(),
    }
}

fn fingerprint(value: &dyn ValueView, depth: u32) -> Option<u64> {
    // Very deep or symbolic values use the general comparison path.
    if depth > 64 {
        return None;
    }
    let value = unwrap_default(value);
    let mut hash = FxHasher::default();
    let kind = value.kind();
    match kind {
        ValueKind::Int | ValueKind::Float => ValueKind::Number.hash(&mut hash),
        _ => kind.hash(&mut hash),
    }
    match kind {
        ValueKind::Null => {}
        ValueKind::Bool => value.as_bool()?.hash(&mut hash),
        ValueKind::String => value.as_str()?.hash(&mut hash),
        ValueKind::Bytes => value.as_bytes()?.hash(&mut hash),
        // CueFloat hashes normalized exact decimals. Do not round to f64.
        ValueKind::Int => CueFloat::from_cue_int(value.as_int()?).hash(&mut hash),
        ValueKind::Float => value.as_float()?.hash(&mut hash),
        ValueKind::List => {
            value.list_len().hash(&mut hash);
            for i in 0..value.list_len() {
                fingerprint(value.list_elem(i)?, depth + 1)?.hash(&mut hash);
            }
        }
        ValueKind::Struct => {
            // CUE equality ignores field order, optional and hidden fields.
            let mut sum = 0u64;
            for i in 0..value.struct_len() {
                let (field, child) = value.struct_field_ref(i)?;
                if !field.is_exported_data() {
                    continue;
                }
                let mut entry = FxHasher::default();
                field.label.hash(&mut entry);
                field.is_required.hash(&mut entry);
                fingerprint(child, depth + 1)?.hash(&mut entry);
                sum = sum.wrapping_add(entry.finish());
            }
            sum.hash(&mut hash);
        }
        _ => return None,
    }
    Some(hash.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rscue_core::{
        MaterializedList, MaterializedStruct, MaterializedValue as Value, parse_cue_float,
    };

    #[test]
    fn optimized_comparison_has_the_same_result_and_error_order_as_pairwise() {
        let pool = [
            Value::Null,
            Value::bool(true),
            Value::int(1),
            Value::Float(Some(parse_cue_float("1.000").unwrap())),
            Value::string("1"),
            Value::bytes(b"1"),
            Value::Struct(
                MaterializedStruct::new()
                    .with_field("x", Value::int(1))
                    .with_field("y", Value::string("v")),
            ),
            Value::Struct(
                MaterializedStruct::new()
                    .with_field("y", Value::string("v"))
                    .with_field("x", Value::Float(Some(parse_cue_float("1.0").unwrap()))),
            ),
            Value::List(MaterializedList::closed(vec![Value::int(1)])),
            Value::List(MaterializedList::closed(vec![Value::Float(Some(
                parse_cue_float("1.0").unwrap(),
            ))])),
            Value::Top,
        ];
        let padding: Vec<_> = (10..26).map(Value::int).collect();
        for (i, x) in pool.iter().enumerate() {
            for (j, y) in pool.iter().enumerate() {
                let mut values = padding
                    .iter()
                    .map(|v| v as &dyn ValueView)
                    .collect::<Vec<_>>();
                values[0] = x;
                values[15] = y;
                // A duplicate seen earlier in a forward scan must not
                // mask a duplicate with the smaller first index.
                values[8] = &padding[7];
                assert_eq!(duplicate(&values), pairwise(&values), "pair {i} {j}");
                values.reverse();
                assert_eq!(duplicate(&values), pairwise(&values), "reversed {i} {j}");
            }
        }
    }
}
