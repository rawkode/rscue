//! CUE `"list"` standard library package.

mod unique;

use std::cmp::Ordering;
use std::sync::Arc;

use rscue_core::num::{CueInt, CueNumber, CueNumericOps, NumericOps};
use rscue_core::value::{
    Attr, BottomKind, MaterializedList, MaterializedStruct, MaterializedValue, ValidatorConstraint,
    ValidatorError, ValueKind, ValueView, ValueViewExt,
};

use crate::helpers::{
    all_fields_equal, check_not_bottom, cue_values_cmp, materialize_view, require_closed_list,
    require_i64, require_list_view, require_number, require_number_list, require_string_list,
    unwrap_default, validate_against_schema,
};
use crate::traits::{
    DefaultStdlibPackage, ParameterizedValidatorBuiltin, StdlibPackage, ZeroArgValidatorBuiltin,
};
use rscue_export::cue::diagnostic_argument;

const MAX_RANGE_STEPS: usize = 1_000_000;
const MAX_REPEAT_COUNT: i64 = 1_000_000;

/// Builds the `"list"` standard library package.
pub fn build_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("list")
        .with_fn("Avg", 1, 1, avg)
        .with_fn("Concat", 1, 1, concat)
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "list",
            "Contains",
            1,
            false,
            |args| {
                let target = materialize_view(args[0])?;
                Ok(Arc::new(ContainsValidator { target }))
            },
        ))
        .with_fn("Drop", 2, 2, drop_elems)
        .with_fn("FlattenN", 2, 2, flatten_n)
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "list",
            "IsSorted",
            1,
            false,
            |args| {
                Ok(Arc::new(IsSortedValidator(detect_builtin_comparator(
                    args[0],
                )?)))
            },
        ))
        .with_builtin(ZeroArgValidatorBuiltin::new(
            "list",
            "IsSortedStrings",
            IsSortedStringsValidator,
            false,
        ))
        .with_fn("Max", 1, 1, max_num)
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "list",
            "MaxItems",
            1,
            false,
            |args| {
                let n = require_i64(args[0], "list.MaxItems n")?;
                Ok(Arc::new(ItemCountValidator {
                    is_min: false,
                    limit: n,
                }))
            },
        ))
        .with_fn("Min", 1, 1, min_num)
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "list",
            "MinItems",
            1,
            false,
            |args| {
                let n = require_i64(args[0], "list.MinItems n")?;
                Ok(Arc::new(ItemCountValidator {
                    is_min: true,
                    limit: n,
                }))
            },
        ))
        .with_builtin(ParameterizedValidatorBuiltin::new(
            "list",
            "MatchN",
            2,
            false,
            |args| {
                let n_schema = materialize_view(args[0])?;
                let match_schema = materialize_view(args[1])?;
                Ok(Arc::new(MatchNValidator {
                    n_schema,
                    match_schema,
                }))
            },
        ))
        .with_fn("Product", 1, 1, product)
        .with_fn("Range", 3, 3, range)
        .with_fn("Repeat", 2, 2, repeat)
        .with_fn("Reverse", 1, 1, reverse)
        .with_fn("Slice", 3, 3, slice)
        .with_fn("Sort", 2, 2, sort)
        .with_fn("SortStable", 2, 2, sort)
        .with_fn("SortStrings", 1, 1, sort_strings)
        .with_fn("Sum", 1, 1, sum)
        .with_fn("Take", 2, 2, take)
        .with_builtin(ZeroArgValidatorBuiltin::new(
            "list",
            "UniqueItems",
            UniqueItemsValidator,
            false,
        ))
        .with_const("Comparer", comparer_template())
        .with_const("Ascending", ascending_template())
        .with_const("Descending", descending_template())
}

fn comparer_template() -> MaterializedValue {
    MaterializedValue::Struct(
        MaterializedStruct::new()
            .with_field("T", MaterializedValue::Top)
            .with_field("x", MaterializedValue::Top)
            .with_field("y", MaterializedValue::Top)
            .with_field("less", MaterializedValue::Bool(None)),
    )
}

fn ascending_template() -> MaterializedValue {
    let number_or_string = MaterializedValue::disjunction(vec![
        rscue_core::value::DisjunctionVariant {
            is_default: false,
            value: MaterializedValue::Number,
        },
        rscue_core::value::DisjunctionVariant {
            is_default: false,
            value: MaterializedValue::String(None),
        },
    ]);
    MaterializedValue::Struct(
        MaterializedStruct::new()
            .with_attr(Attr::new(
                "rscue_cmp",
                "ascending",
                "@rscue_cmp(ascending)",
            ))
            .with_field("T", number_or_string.clone())
            .with_field("x", number_or_string.clone())
            .with_field("y", number_or_string)
            .with_field("less", MaterializedValue::Bool(None)),
    )
}

fn descending_template() -> MaterializedValue {
    let number_or_string = MaterializedValue::disjunction(vec![
        rscue_core::value::DisjunctionVariant {
            is_default: false,
            value: MaterializedValue::Number,
        },
        rscue_core::value::DisjunctionVariant {
            is_default: false,
            value: MaterializedValue::String(None),
        },
    ]);
    MaterializedValue::Struct(
        MaterializedStruct::new()
            .with_attr(Attr::new(
                "rscue_cmp",
                "descending",
                "@rscue_cmp(descending)",
            ))
            .with_field("T", number_or_string.clone())
            .with_field("x", number_or_string.clone())
            .with_field("y", number_or_string)
            .with_field("less", MaterializedValue::Bool(None)),
    )
}

#[derive(Debug)]
struct ItemCountValidator {
    is_min: bool,
    limit: i64,
}

impl ValidatorConstraint for ItemCountValidator {
    fn name(&self) -> &str {
        if self.is_min {
            "list.MinItems"
        } else {
            "list.MaxItems"
        }
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let list = require_list_view(value, self.name())?;
        let count = list.list_len() as i64;
        let is_open = list.list_is_open();
        if self.is_min {
            if count >= self.limit {
                Ok(())
            } else if is_open {
                Err(ValidatorError::incomplete(format!(
                    "len(list) < MinItems({}) ({count} < {})",
                    self.limit, self.limit
                )))
            } else {
                Err(ValidatorError::conflict(format!(
                    "invalid value {} (does not satisfy {}): len(list) < MinItems({}) ({count} < {})",
                    diagnostic_argument(value),
                    self.describe(),
                    self.limit,
                    self.limit
                )))
            }
        } else if count <= self.limit {
            Ok(())
        } else {
            Err(ValidatorError::conflict(format!(
                "invalid value {} (does not satisfy {}): len(list) > MaxItems({}) ({count} > {})",
                diagnostic_argument(value),
                self.describe(),
                self.limit,
                self.limit
            )))
        }
    }

    fn describe(&self) -> String {
        format!("{}({})", self.name(), self.limit)
    }
}

#[derive(Debug)]
struct UniqueItemsValidator;

impl ValidatorConstraint for UniqueItemsValidator {
    fn name(&self) -> &str {
        "list.UniqueItems"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn predicate(&self, value: &dyn ValueView) -> Result<bool, ValidatorError> {
        let elems = require_closed_list(value, self.name())?;
        Ok(unique::duplicate(&elems)?.is_none())
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let elems = require_closed_list(value, self.name())?;
        if let Some((i, j)) = unique::duplicate(&elems)? {
            let duplicate = if elems[i].is_concrete()
                && !matches!(elems[i].kind(), ValueKind::List | ValueKind::Struct)
            {
                format!("equal value ({})", diagnostic_argument(elems[i]))
            } else {
                "equal values".to_owned()
            };
            let kind = if unique::is_final(elems[j]) {
                BottomKind::Conflict
            } else {
                BottomKind::Incomplete
            };
            return Err(ValidatorError::new(
                kind,
                format!(
                    "invalid value {} (does not satisfy {}): {duplicate} at position {i} and {j}",
                    diagnostic_argument(value),
                    self.name(),
                ),
            ));
        }
        Ok(())
    }

    fn describe(&self) -> String {
        "list.UniqueItems()".to_string()
    }
}

#[derive(Debug)]
struct ContainsValidator {
    target: MaterializedValue,
}

impl ContainsValidator {
    fn target_is_incomplete(&self) -> bool {
        let target = unwrap_default(&self.target);
        !matches!(
            target.kind(),
            ValueKind::Struct | ValueKind::List | ValueKind::Bottom | ValueKind::Disjunction
        ) && !target.is_concrete()
    }
}

impl ValidatorConstraint for ContainsValidator {
    fn name(&self) -> &str {
        "list.Contains"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn predicate(&self, value: &dyn ValueView) -> Result<bool, ValidatorError> {
        let list = require_list_view(value, self.name())?;
        let target = unwrap_default(&self.target);
        check_not_bottom(target)?;
        if target.kind() == ValueKind::Disjunction {
            return Err(crate::helpers::unresolved_disjunction(target));
        }
        // A list or struct can be compared before every member becomes
        // concrete. A scalar target needs a resolved value.
        if self.target_is_incomplete() {
            return Err(ValidatorError::incomplete(
                "error in call to list.Contains: non-concrete argument 1",
            ));
        }
        for elem in list.iter_list() {
            if all_fields_equal(elem, target)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let message = || {
            format!(
                "invalid value {} (does not satisfy list.Contains({}))",
                diagnostic_argument(value),
                diagnostic_argument(&self.target)
            )
        };
        match self.predicate(value) {
            Ok(true) => Ok(()),
            Ok(false) => Err(ValidatorError::conflict(message())),
            Err(err) if err.kind.is_incomplete() && self.target_is_incomplete() => Err(
                ValidatorError::incomplete(format!("{}: non-concrete argument 1", message())),
            ),
            Err(err) => Err(err),
        }
    }

    fn describe(&self) -> String {
        let options = rscue_export::CueOptions::eval().with_top_level_braces(true);
        match rscue_export::export_cue_with(&self.target, options) {
            Ok(argument) => format!("list.Contains({})", argument.trim()),
            Err(_) => "list.Contains(...)".into(),
        }
    }
}

#[derive(Debug)]
struct IsSortedStringsValidator;

impl ValidatorConstraint for IsSortedStringsValidator {
    fn name(&self) -> &str {
        "list.IsSortedStrings"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let strs = require_string_list(value, "list.IsSortedStrings")?;
        for w in strs.windows(2) {
            if w[0] > w[1] {
                return Err(ValidatorError::conflict(format!(
                    "list is not sorted: {:?} > {:?}",
                    w[0], w[1]
                )));
            }
        }
        Ok(())
    }

    fn describe(&self) -> String {
        "list.IsSortedStrings()".to_string()
    }
}

#[derive(Debug)]
struct MatchNValidator {
    n_schema: MaterializedValue,
    match_schema: MaterializedValue,
}

impl ValidatorConstraint for MatchNValidator {
    fn name(&self) -> &str {
        "list.MatchN"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let elems = require_closed_list(value, "list.MatchN")?;
        let mut matched: i64 = 0;
        for elem in elems {
            if validate_against_schema(elem, &self.match_schema, true).is_ok() {
                matched += 1;
            }
        }
        let count_val = MaterializedValue::int(matched);
        validate_against_schema(&count_val, &self.n_schema, true).map_err(|e| {
            ValidatorError::conflict(format!(
                "match count {matched} does not satisfy count constraint: {e}"
            ))
        })
    }

    fn describe(&self) -> String {
        "list.MatchN(...)".to_string()
    }
}

fn avg(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let nums = require_number_list(args[0], "list.Avg")?;
    if nums.is_empty() {
        return Err(ValidatorError::new(BottomKind::EvalError, "empty list"));
    }
    let ops = CueNumericOps::default();
    let mut total = CueNumber::Int(CueInt::zero());
    for n in &nums {
        total = ops
            .add(&total, n)
            .map_err(|e| ValidatorError::new(BottomKind::EvalError, e.to_string()))?;
    }
    let count = CueNumber::Int(CueInt::Small(nums.len() as i128));
    let q = ops
        .div_float(&total, &count)
        .map_err(|e| ValidatorError::new(BottomKind::EvalError, e.to_string()))?;
    Ok(MaterializedValue::Float(Some(q.normalized())))
}

fn sum(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let nums = require_number_list(args[0], "list.Sum")?;
    let ops = CueNumericOps::default();
    let mut total = CueNumber::Int(CueInt::zero());
    for n in &nums {
        total = ops
            .add(&total, n)
            .map_err(|e| ValidatorError::new(BottomKind::EvalError, e.to_string()))?;
    }
    Ok(number_to_materialized(total))
}

fn product(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let nums = require_number_list(args[0], "list.Product")?;
    let ops = CueNumericOps::default();
    let mut total = CueNumber::Int(CueInt::one());
    for n in &nums {
        total = ops
            .mul(&total, n)
            .map_err(|e| ValidatorError::new(BottomKind::EvalError, e.to_string()))?;
    }
    Ok(number_to_materialized(total))
}

fn max_num(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let nums = require_number_list(args[0], "list.Max")?;
    if nums.is_empty() {
        return Err(ValidatorError::new(BottomKind::EvalError, "empty list"));
    }
    let ops = CueNumericOps::default();
    let mut best = nums[0].clone();
    for n in &nums[1..] {
        if ops.cmp_num(&best, n) == Ordering::Less {
            best = n.clone();
        }
    }
    Ok(number_to_materialized(best))
}

fn min_num(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let nums = require_number_list(args[0], "list.Min")?;
    if nums.is_empty() {
        return Err(ValidatorError::new(BottomKind::EvalError, "empty list"));
    }
    let ops = CueNumericOps::default();
    let mut best = nums[0].clone();
    for n in &nums[1..] {
        if ops.cmp_num(&best, n) == Ordering::Greater {
            best = n.clone();
        }
    }
    Ok(number_to_materialized(best))
}

fn range(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let start = require_number(args[0], "list.Range start")?;
    let limit = require_number(args[1], "list.Range limit")?;
    let step = require_number(args[2], "list.Range step")?;
    let ops = CueNumericOps::default();
    let zero = CueNumber::Int(CueInt::zero());

    let step_cmp = ops.cmp_num(&step, &zero);
    if step_cmp == Ordering::Equal {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "step must be non zero",
        ));
    }
    if step_cmp == Ordering::Greater && ops.cmp_num(&start, &limit) == Ordering::Greater {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "end must be greater than start when step is positive",
        ));
    }
    if step_cmp == Ordering::Less && ops.cmp_num(&start, &limit) == Ordering::Less {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "end must be less than start when step is negative",
        ));
    }

    let mut out = Vec::new();
    let mut cur = start;
    loop {
        let cmp = ops.cmp_num(&cur, &limit);
        if step_cmp == Ordering::Greater && cmp != Ordering::Less {
            break;
        }
        if step_cmp == Ordering::Less && cmp != Ordering::Greater {
            break;
        }
        if out.len() >= MAX_RANGE_STEPS {
            return Err(ValidatorError::new(
                BottomKind::EvalError,
                format!("list.Range exceeded maximum length of {MAX_RANGE_STEPS}"),
            ));
        }
        out.push(number_to_materialized(cur.clone()));
        cur = ops
            .add(&cur, &step)
            .map_err(|e| ValidatorError::new(BottomKind::EvalError, e.to_string()))?;
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn concat(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let outer = require_closed_list(args[0], "list.Concat")?;
    let mut out = Vec::new();
    for (idx, item) in outer.into_iter().enumerate() {
        let inner = require_closed_list(item, &format!("list.Concat[{idx}]"))?;
        for elem in inner {
            out.push(materialize_view(elem)?);
        }
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn flatten_n(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let depth = require_i64(args[1], "list.FlattenN depth")?;
    let mut out = Vec::new();
    flatten_rec(args[0], depth, &mut out)?;
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn flatten_rec(
    v: &dyn ValueView,
    depth: i64,
    out: &mut Vec<MaterializedValue>,
) -> Result<(), ValidatorError> {
    let elems = require_closed_list(v, "list.FlattenN")?;
    for elem in elems {
        let elem = unwrap_default(elem);
        check_not_bottom(elem)?;
        if elem.kind() == ValueKind::List && depth != 0 {
            flatten_rec(elem, depth - 1, out)?;
        } else {
            out.push(materialize_view(elem)?);
        }
    }
    Ok(())
}

fn drop_elems(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let elems = require_closed_list(args[0], "list.Drop")?;
    let n = require_i64(args[1], "list.Drop n")?;
    if n < 0 {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "negative index",
        ));
    }
    let start = (n as usize).min(elems.len());
    let mut out = Vec::with_capacity(elems.len() - start);
    for elem in &elems[start..] {
        out.push(materialize_view(*elem)?);
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn take(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let elems = require_closed_list(args[0], "list.Take")?;
    let n = require_i64(args[1], "list.Take n")?;
    if n < 0 {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "negative index",
        ));
    }
    let count = (n as usize).min(elems.len());
    let mut out = Vec::with_capacity(count);
    for elem in &elems[..count] {
        out.push(materialize_view(*elem)?);
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn slice(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let elems = require_closed_list(args[0], "list.Slice")?;
    let i = require_i64(args[1], "list.Slice i")?;
    let j = require_i64(args[2], "list.Slice j")?;
    if i < 0 {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "negative index",
        ));
    }
    if i > j {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            format!("invalid index: {i} > {j}"),
        ));
    }
    if (i as usize) > elems.len() || (j as usize) > elems.len() {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "slice bounds out of range",
        ));
    }
    let mut out = Vec::with_capacity((j - i) as usize);
    for elem in &elems[i as usize..j as usize] {
        out.push(materialize_view(*elem)?);
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn repeat(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let elems = require_closed_list(args[0], "list.Repeat")?;
    let count = require_i64(args[1], "list.Repeat count")?;
    if count < 0 {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "negative count",
        ));
    }
    if count > MAX_REPEAT_COUNT {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            format!("count {count} exceeds limit of {MAX_REPEAT_COUNT}"),
        ));
    }
    let mut mat = Vec::with_capacity(elems.len());
    for elem in elems {
        mat.push(materialize_view(elem)?);
    }
    let mut out = Vec::with_capacity(mat.len() * count as usize);
    for _ in 0..count {
        out.extend(mat.iter().cloned());
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn reverse(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let elems = require_closed_list(args[0], "list.Reverse")?;
    let mut out = Vec::with_capacity(elems.len());
    for elem in elems.into_iter().rev() {
        out.push(materialize_view(elem)?);
    }
    Ok(MaterializedValue::List(MaterializedList::closed(out)))
}

fn sort_strings(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let mut strs: Vec<String> = require_string_list(args[0], "list.SortStrings")?
        .into_iter()
        .map(str::to_string)
        .collect();
    strs.sort();
    let elems = strs.into_iter().map(MaterializedValue::string).collect();
    Ok(MaterializedValue::List(MaterializedList::closed(elems)))
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum BuiltinComparatorKind {
    Ascending,
    Descending,
}

fn detect_builtin_comparator(cmp: &dyn ValueView) -> Result<BuiltinComparatorKind, ValidatorError> {
    let cmp = unwrap_default(cmp);
    check_not_bottom(cmp)?;
    if cmp.kind() != ValueKind::Struct {
        return Err(ValidatorError::new(
            BottomKind::EvalError,
            "list.Sort comparator must be a struct",
        ));
    }
    for attr in cmp.struct_attrs() {
        if attr.name == "rscue_cmp" {
            if attr.body == "ascending" {
                return Ok(BuiltinComparatorKind::Ascending);
            }
            if attr.body == "descending" {
                return Ok(BuiltinComparatorKind::Descending);
            }
        }
    }
    Err(ValidatorError::new(
        BottomKind::EvalError,
        "custom CUE comparator requires evaluator context; use list.Ascending/list.Descending or sort_with_comparator",
    ))
}

impl BuiltinComparatorKind {
    fn less(self, a: &dyn ValueView, b: &dyn ValueView) -> Result<bool, ValidatorError> {
        // Only an out-of-order pair is a negative validator result.
        // Incomparable values are an error even in a boolean call.
        let ord = cue_values_cmp(a, b).map_err(|mut e| {
            if e.kind == BottomKind::Conflict {
                e.kind = BottomKind::EvalError;
            }
            e
        })?;
        Ok(match self {
            Self::Ascending => ord == Ordering::Less,
            Self::Descending => ord == Ordering::Greater,
        })
    }
}

fn sort(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    let kind = detect_builtin_comparator(args[1])?;
    sort_with_comparator(args[0], |a, b| kind.less(a, b))
}

#[derive(Debug)]
struct IsSortedValidator(BuiltinComparatorKind);

impl ValidatorConstraint for IsSortedValidator {
    fn name(&self) -> &str {
        "list.IsSorted"
    }

    fn expected_kind(&self) -> ValueKind {
        ValueKind::List
    }

    fn describe(&self) -> String {
        format!("list.IsSorted(list.{:?})", self.0)
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        if is_sorted_with_comparator(value, |a, b| self.0.less(a, b))? {
            Ok(())
        } else {
            Err(ValidatorError::conflict("list is not sorted"))
        }
    }
}

/// Evaluates `list.Sort` using an arbitrary `less(x, y)` comparator callback
/// (allowing `rscue-evaluator` to plug in CUE expression evaluation for custom comparators).
pub fn sort_with_comparator<F>(
    list_view: &dyn ValueView,
    mut less: F,
) -> Result<MaterializedValue, ValidatorError>
where
    F: FnMut(&dyn ValueView, &dyn ValueView) -> Result<bool, ValidatorError>,
{
    let elems = require_closed_list(list_view, "list.Sort")?;
    let mut items = Vec::with_capacity(elems.len());
    for elem in elems {
        items.push(materialize_view(elem)?);
    }
    try_sort_by(&mut items, |a, b| less(a, b))?;
    Ok(MaterializedValue::List(MaterializedList::closed(items)))
}

/// Sort in place and stop invoking the comparator on its first error.
/// The evaluator can sort vertex IDs here without copying CUE values.
pub fn try_sort_by<T, E>(
    items: &mut [T],
    mut less: impl FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let mut err = None;
    items.sort_by(|a, b| {
        if err.is_some() {
            return Ordering::Equal;
        }
        match less(a, b) {
            Ok(true) => Ordering::Less,
            Ok(false) => match less(b, a) {
                Ok(true) => Ordering::Greater,
                Ok(false) => Ordering::Equal,
                Err(e) => {
                    err = Some(e);
                    Ordering::Equal
                }
            },
            Err(e) => {
                err = Some(e);
                Ordering::Equal
            }
        }
    });
    err.map_or(Ok(()), Err)
}

/// Evaluates `list.IsSorted` using an arbitrary `less(x, y)` comparator callback.
pub fn is_sorted_with_comparator<F>(
    list_view: &dyn ValueView,
    mut less: F,
) -> Result<bool, ValidatorError>
where
    F: FnMut(&dyn ValueView, &dyn ValueView) -> Result<bool, ValidatorError>,
{
    let elems = require_closed_list(list_view, "list.IsSorted")?;
    for i in 1..elems.len() {
        if less(elems[i], elems[i - 1])? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[inline]
fn number_to_materialized(n: CueNumber) -> MaterializedValue {
    match n {
        CueNumber::Int(i) => MaterializedValue::Int(Some(i)),
        CueNumber::Float(f) => MaterializedValue::Float(Some(f)),
    }
}
