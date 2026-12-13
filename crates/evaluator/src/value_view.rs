//! Zero-copy `rscue_core::ValueView` implementations over evaluated graph nodes.
//!
//! Provides:
//! - [`ArenaView`]: zero-`Arc`, zero-scalar-allocation borrowed view over `(&EvalArena, &FxInterner, VertexId)`
//!   used when invoking `rscue-stdlib` builtins/validators during evaluation.
//! - [`EvalNode`]: memoized DAG node preserving shared subgraphs without duplication.
//! - [`EvaluatedValue`] / [`EvalValueView`]: owned evaluation output implementing [`ValueView`].

pub(crate) mod partial;

use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use rscue_core::{
    Attr, BottomData, BottomInfo, BottomKind, BoundOp, CueFloat, CueInt, CueNumericOps, Diagnostic,
    FieldDoc, FieldInfo, FxInterner, IncompleteExpression, Interner, NumericOps, Span, Spanned,
    ValidatorConstraint, ValidatorError, ValueKind, ValueView,
};
use rscue_hir::HirArena;
use rscue_parser::FieldConstraint;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::error::BottomPayload;
use crate::graph::{
    BoundConstraint, BoundRhs, ConjunctSource, DisjunctionData, EvalArena, EvalState, VertexId,
    VertexValue,
};

// ============================================================================
// Composite Bound + Base-Type Validator (for `ValueView` inspection)
// ============================================================================

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BaseKindConstraint {
    Any,
    Int,
    Float,
    Number,
    String,
    Bytes,
}

#[derive(Debug)]
struct CompositeConstraint {
    base: BaseKindConstraint,
    bounds: Vec<(BoundOp, MaterializedBoundRhs)>,
    validators: SmallVec<[Arc<dyn ValidatorConstraint>; 2]>,
    desc: String,
}

#[derive(Clone, Debug)]
enum MaterializedBoundRhs {
    Null,
    Bool(bool),
    Int(CueInt),
    Float(CueFloat),
    String(String),
    Bytes(Vec<u8>),
    Node(Arc<EvalNode>),
}

impl CompositeConstraint {
    fn from_parts(
        base: BaseKindConstraint,
        bounds: &[BoundConstraint],
        validators: &[Arc<dyn ValidatorConstraint>],
        arena: &EvalArena,
        interner: &FxInterner,
        memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    ) -> Self {
        let mut bound_pairs = Vec::with_capacity(bounds.len());
        let mut parts: Vec<String> = Vec::new();
        match base {
            BaseKindConstraint::Int => parts.push("int".to_string()),
            BaseKindConstraint::Float => parts.push("float".to_string()),
            BaseKindConstraint::Number => parts.push("number".to_string()),
            BaseKindConstraint::String => parts.push("string".to_string()),
            BaseKindConstraint::Bytes => parts.push("bytes".to_string()),
            BaseKindConstraint::Any => {}
        }
        for b in bounds {
            let mrhs = match &b.rhs {
                BoundRhs::Null => {
                    parts.push(format!("{}null", b.op));
                    MaterializedBoundRhs::Null
                }
                BoundRhs::Bool(v) => {
                    parts.push(format!("{}{v}", b.op));
                    MaterializedBoundRhs::Bool(*v)
                }
                BoundRhs::Int(i) => {
                    parts.push(format!("{}{i}", b.op));
                    MaterializedBoundRhs::Int(i.clone())
                }
                BoundRhs::Float(f) => {
                    parts.push(format!("{}{}", b.op, format_float_cue(f)));
                    MaterializedBoundRhs::Float(f.clone())
                }
                BoundRhs::String(s) => {
                    parts.push(format!("{}{s:?}", b.op));
                    MaterializedBoundRhs::String(s.clone())
                }
                BoundRhs::Bytes(bs) => {
                    parts.push(format!("{}{bs:?}", b.op));
                    MaterializedBoundRhs::Bytes(bs.clone())
                }
                BoundRhs::Vertex(vid) => {
                    let node = freeze_vertex(*vid, arena, interner, memo);
                    parts.push(format!("{}{:?}", b.op, node.kind()));
                    MaterializedBoundRhs::Node(node)
                }
            };
            bound_pairs.push((b.op, mrhs));
        }
        for v in validators {
            parts.push(v.describe());
        }
        Self {
            base,
            bounds: bound_pairs,
            validators: validators.iter().cloned().collect(),
            desc: parts.join(" & "),
        }
    }
}

impl ValidatorConstraint for CompositeConstraint {
    fn name(&self) -> &str {
        if self.validators.len() == 1 && self.bounds.is_empty() && self.base == BaseKindConstraint::Any
        {
            self.validators[0].name()
        } else {
            "constraint"
        }
    }

    fn expected_kind(&self) -> ValueKind {
        match self.base {
            BaseKindConstraint::Int => ValueKind::Int,
            BaseKindConstraint::Float => ValueKind::Float,
            BaseKindConstraint::Number => ValueKind::Number,
            BaseKindConstraint::String => ValueKind::String,
            BaseKindConstraint::Bytes => ValueKind::Bytes,
            BaseKindConstraint::Any => self
                .validators
                .first()
                .map_or(ValueKind::Top, |v| v.expected_kind()),
        }
    }

    fn validate(&self, value: &dyn ValueView) -> Result<(), ValidatorError> {
        let k = value.kind();
        match self.base {
            BaseKindConstraint::Int if k != ValueKind::Int => {
                return Err(ValidatorError::conflict(format!("mismatched types {k:?} and int")));
            }
            BaseKindConstraint::Float if k != ValueKind::Float => {
                return Err(ValidatorError::conflict(format!("mismatched types {k:?} and float")));
            }
            BaseKindConstraint::Number
                if !matches!(k, ValueKind::Int | ValueKind::Float | ValueKind::Number) =>
            {
                return Err(ValidatorError::conflict(format!(
                    "mismatched types {k:?} and number"
                )));
            }
            BaseKindConstraint::String if k != ValueKind::String => {
                return Err(ValidatorError::conflict(format!(
                    "mismatched types {k:?} and string"
                )));
            }
            BaseKindConstraint::Bytes if k != ValueKind::Bytes => {
                return Err(ValidatorError::conflict(format!("mismatched types {k:?} and bytes")));
            }
            _ => {}
        }
        if !value.is_concrete() {
            return Err(ValidatorError::incomplete("incomplete value for constraint"));
        }
        let ops = CueNumericOps::default();
        for (op, rhs) in &self.bounds {
            check_materialized_bound(*op, rhs, value, &ops)?;
        }
        for v in &self.validators {
            v.validate(value)?;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.desc.clone()
    }
}

fn check_materialized_bound(
    op: BoundOp,
    rhs: &MaterializedBoundRhs,
    val: &dyn ValueView,
    ops: &CueNumericOps,
) -> Result<(), ValidatorError> {
    match op {
        BoundOp::Eq | BoundOp::Ne => {
            let equal = match (rhs, val.kind()) {
                (MaterializedBoundRhs::Null, ValueKind::Null) => true,
                (MaterializedBoundRhs::Null, _) => false,
                (MaterializedBoundRhs::Bool(b), ValueKind::Bool) => val.as_bool() == Some(*b),
                (MaterializedBoundRhs::Int(i), ValueKind::Int | ValueKind::Float) => {
                    let Some(vn) = val.as_number() else {
                        return Err(ValidatorError::incomplete("non-concrete number"));
                    };
                    ops.eq_num(&vn, &rscue_core::CueNumber::Int(i.clone()))
                }
                (MaterializedBoundRhs::Float(f), ValueKind::Int | ValueKind::Float) => {
                    let Some(vn) = val.as_number() else {
                        return Err(ValidatorError::incomplete("non-concrete number"));
                    };
                    ops.eq_num(&vn, &rscue_core::CueNumber::Float(f.clone()))
                }
                (MaterializedBoundRhs::String(s), ValueKind::String) => val.as_str() == Some(s.as_str()),
                (MaterializedBoundRhs::Bytes(b), ValueKind::Bytes) => val.as_bytes() == Some(b.as_slice()),
                (MaterializedBoundRhs::Node(expected), kind) if expected.kind() == kind => {
                    views_structurally_equal(expected.as_ref(), val, ops)
                }
                _ => {
                    return Err(ValidatorError::conflict(format!(
                        "mismatched types for {op} bound"
                    )));
                }
            };
            if equal != (op == BoundOp::Eq) {
                Err(ValidatorError::conflict(format!(
                    "value violates {op} bound"
                )))
            } else {
                Ok(())
            }
        }
        BoundOp::Lt | BoundOp::Le | BoundOp::Gt | BoundOp::Ge => {
            let ord = match rhs {
                MaterializedBoundRhs::Int(i) => {
                    let Some(vn) = val.as_number() else {
                        return Err(ValidatorError::conflict("expected number for numeric bound"));
                    };
                    ops.cmp_num(&vn, &rscue_core::CueNumber::Int(i.clone()))
                }
                MaterializedBoundRhs::Float(f) => {
                    let Some(vn) = val.as_number() else {
                        return Err(ValidatorError::conflict("expected number for numeric bound"));
                    };
                    ops.cmp_num(&vn, &rscue_core::CueNumber::Float(f.clone()))
                }
                MaterializedBoundRhs::String(s) => {
                    let Some(vs) = val.as_str() else {
                        return Err(ValidatorError::conflict("expected string for string bound"));
                    };
                    vs.cmp(s.as_str())
                }
                MaterializedBoundRhs::Bytes(b) => {
                    let Some(vb) = val.as_bytes() else {
                        return Err(ValidatorError::conflict("expected bytes for bytes bound"));
                    };
                    vb.cmp(b.as_slice())
                }
                _ => return Err(ValidatorError::conflict("invalid ordered bound")),
            };
            let ok = match op {
                BoundOp::Lt => ord == Ordering::Less,
                BoundOp::Le => ord != Ordering::Greater,
                BoundOp::Gt => ord == Ordering::Greater,
                BoundOp::Ge => ord != Ordering::Less,
                _ => unreachable!(),
            };
            if ok {
                Ok(())
            } else {
                Err(ValidatorError::conflict(format!("value out of bound {op}")))
            }
        }
        BoundOp::Match | BoundOp::NotMatch => {
            let MaterializedBoundRhs::String(pat) = rhs else {
                return Err(ValidatorError::conflict("regex bound requires string"));
            };
            let Some(vs) = val.as_str() else {
                return Err(ValidatorError::conflict("regex bound requires string target"));
            };
            let m = crate::graph::cached_regex_match(pat, vs)
                .map_err(|e| ValidatorError::new(BottomKind::EvalError, e))?;
            let ok = if op == BoundOp::Match { m } else { !m };
            if ok {
                Ok(())
            } else {
                Err(ValidatorError::conflict(format!(
                    "value {vs:?} does not match {op} {pat:?}"
                )))
            }
        }
    }
}

fn views_structurally_equal(a: &dyn ValueView, b: &dyn ValueView, ops: &CueNumericOps) -> bool {
    if a.kind() != b.kind() {
        if let (Some(na), Some(nb)) = (a.as_number(), b.as_number()) {
            return ops.eq_num(&na, &nb);
        }
        return false;
    }
    match a.kind() {
        ValueKind::Null => true,
        ValueKind::Bool => a.as_bool() == b.as_bool(),
        ValueKind::Int | ValueKind::Float => a
            .as_number()
            .zip(b.as_number())
            .is_some_and(|(na, nb)| ops.eq_num(&na, &nb)),
        ValueKind::String => a.as_str() == b.as_str(),
        ValueKind::Bytes => a.as_bytes() == b.as_bytes(),
        ValueKind::List => {
            if a.list_len() != b.list_len() || a.list_is_open() != b.list_is_open() {
                return false;
            }
            (0..a.list_len()).all(|i| {
                a.list_elem(i)
                    .zip(b.list_elem(i))
                    .is_some_and(|(ea, eb)| views_structurally_equal(ea, eb, ops))
            })
        }
        ValueKind::Struct => {
            let fa: Vec<_> = (0..a.struct_len())
                .filter_map(|i| a.struct_field(i))
                .filter(|(info, _)| info.is_exported_data() && !info.is_optional)
                .collect();
            let fb_count = (0..b.struct_len())
                .filter_map(|i| b.struct_field(i))
                .filter(|(info, _)| info.is_exported_data() && !info.is_optional)
                .count();
            if fa.len() != fb_count {
                return false;
            }
            fa.iter().all(|(info, va)| {
                b.lookup_field(&info.label)
                    .is_some_and(|vb| views_structurally_equal(*va, vb, ops))
            })
        }
        _ => false,
    }
}

pub(crate) fn format_float_cue(f: &CueFloat) -> String {
    let mut s = f.to_plain_string();
    if !s.contains(['.', 'e', 'E']) {
        s.push_str(".0");
    }
    s
}

/// Sparse source metadata for structs with documentation or unresolved fields.
/// Entries use the same ordering as the frozen fields.
#[derive(Clone, Debug, Default)]
pub struct StructDiagnostics {
    pending: Option<Arc<BottomData>>,
    incomplete: Vec<(usize, Span)>,
    input_origins: Box<[Span]>,
    docs: Vec<(usize, Arc<FieldDoc>)>,
}

// ============================================================================
// Frozen Memoized DAG Node (`EvalNode` / `EvaluatedValue` / `EvalValueView`)
// ============================================================================

/// Evaluated, DAG-shared CUE node implementing [`ValueView`] directly with zero cloning on inspection.
#[derive(Clone, Debug)]
pub enum EvalNode {
    Top,
    Bottom(BottomData),
    /// Declaration attributes on an embedded non-struct, such as
    /// `{ "x", @yaml(,tag="!Type") }`. Field attributes stay on `FieldInfo`.
    Annotated {
        attrs: Vec<Attr>,
        /// A scalar embedding can still carry CUE definitions, for
        /// example a protobuf enum symbol's #enumValue.
        definitions: Vec<(String, Arc<EvalNode>)>,
        value: Arc<EvalNode>,
    },
    /// Preserve the expression for partial CUE output without making it a
    /// concrete value or suppressing the validation error.
    Deferred {
        error: Box<BottomData>,
        expression: Box<str>,
        conjunct: Option<Arc<EvalNode>>,
        ellipsis: Option<Box<str>>,
    },
    Null,
    Bool(Option<bool>),
    Int(Option<CueInt>),
    Float(Option<CueFloat>),
    Number,
    String(Option<String>),
    Bytes(Option<Vec<u8>>),
    Struct {
        fields: Vec<(FieldInfo, Arc<EvalNode>)>,
        field_index: Option<FxHashMap<String, usize>>,
        diagnostics: Option<Arc<StructDiagnostics>>,
        patterns: Vec<(Arc<EvalNode>, Arc<EvalNode>)>,
        attrs: Vec<Attr>,
        is_closed: bool,
        has_close_constraint: bool,
    },
    List {
        elems: Vec<Arc<EvalNode>>,
        is_open: bool,
        closed_by_definition: bool,
        open_elem: Option<Arc<EvalNode>>,
    },
    Bound {
        bounds: Vec<(BoundOp, Arc<EvalNode>)>,
    },
    Disjunction {
        variants: Vec<(bool, Arc<EvalNode>)>,
        default_node: Option<Arc<EvalNode>>,
    },
    Validator {
        constraint: Arc<dyn ValidatorConstraint>,
        bounds: Vec<(BoundOp, Arc<EvalNode>)>,
    },
}

impl EvalNode {
    /// Metadata is transparent to all value operations except attribute lookup.
    #[inline]
    fn unannotated(&self) -> &Self {
        let mut node = self;
        while let Self::Annotated { value, .. } = node {
            node = value;
        }
        node
    }

    fn bound_rhs_to_node(
        rhs: &BoundRhs,
        arena: &EvalArena,
        interner: &FxInterner,
        memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    ) -> Arc<EvalNode> {
        match rhs {
            BoundRhs::Null => Arc::new(EvalNode::Null),
            BoundRhs::Bool(b) => Arc::new(EvalNode::Bool(Some(*b))),
            BoundRhs::Int(i) => Arc::new(EvalNode::Int(Some(i.clone()))),
            BoundRhs::Float(f) => Arc::new(EvalNode::Float(Some(f.clone()))),
            BoundRhs::String(s) => Arc::new(EvalNode::String(Some(s.clone()))),
            BoundRhs::Bytes(b) => Arc::new(EvalNode::Bytes(Some(b.clone()))),
            BoundRhs::Vertex(vid) => freeze_vertex(*vid, arena, interner, memo),
        }
    }
}

impl ValueView for EvalNode {
    #[inline]
    fn kind(&self) -> ValueKind {
        match self {
            Self::Annotated { value, .. } => value.kind(),
            Self::Top => ValueKind::Top,
            Self::Bottom(_) | Self::Deferred { .. } => ValueKind::Bottom,
            Self::Null => ValueKind::Null,
            Self::Bool(_) => ValueKind::Bool,
            Self::Int(_) => ValueKind::Int,
            Self::Float(_) => ValueKind::Float,
            Self::Number => ValueKind::Number,
            Self::String(_) => ValueKind::String,
            Self::Bytes(_) => ValueKind::Bytes,
            Self::Struct { .. } => ValueKind::Struct,
            Self::List { .. } => ValueKind::List,
            Self::Bound { .. } => ValueKind::Bound,
            Self::Disjunction { .. } => ValueKind::Disjunction,
            Self::Validator { .. } => ValueKind::Validator,
        }
    }

    fn is_concrete(&self) -> bool {
        fn is_concrete_memo(node: &EvalNode, memo: &mut FxHashMap<usize, bool>) -> bool {
            match node {
                EvalNode::Annotated { value, .. } => is_concrete_memo(value, memo),
                EvalNode::Null => true,
                EvalNode::Bool(Some(_))
                | EvalNode::Int(Some(_))
                | EvalNode::Float(Some(_))
                | EvalNode::String(Some(_))
                | EvalNode::Bytes(Some(_)) => true,
                EvalNode::Struct {
                    fields,
                    diagnostics,
                    ..
                } => {
                    if diagnostics.as_ref().is_some_and(|d| d.pending.is_some()) {
                        return false;
                    }
                    let key = (node as *const EvalNode) as usize;
                    if let Some(&cached) = memo.get(&key) {
                        return cached;
                    }
                    memo.insert(key, false);
                    let ok = fields
                        .iter()
                        .filter(|(info, _)| info.is_exported_data())
                        .all(|(info, val)| !info.is_required && is_concrete_memo(val, memo));
                    memo.insert(key, ok);
                    ok
                }
                EvalNode::List { elems, is_open, .. } => {
                    if *is_open {
                        return false;
                    }
                    let key = (node as *const EvalNode) as usize;
                    if let Some(&cached) = memo.get(&key) {
                        return cached;
                    }
                    memo.insert(key, false);
                    let ok = elems.iter().all(|e| is_concrete_memo(e, memo));
                    memo.insert(key, ok);
                    ok
                }
                EvalNode::Top
                | EvalNode::Bottom(_)
                | EvalNode::Deferred { .. }
                | EvalNode::Bool(None)
                | EvalNode::Int(None)
                | EvalNode::Float(None)
                | EvalNode::Number
                | EvalNode::String(None)
                | EvalNode::Bytes(None)
                | EvalNode::Bound { .. }
                | EvalNode::Disjunction { .. }
                | EvalNode::Validator { .. } => false,
            }
        }
        match self {
            Self::Annotated { value, .. } => value.is_concrete(),
            Self::Null => true,
            Self::Bool(Some(_))
            | Self::Int(Some(_))
            | Self::Float(Some(_))
            | Self::String(Some(_))
            | Self::Bytes(Some(_)) => true,
            Self::Struct { .. } | Self::List { .. } => {
                let mut memo = FxHashMap::default();
                is_concrete_memo(self, &mut memo)
            }
            Self::Top
            | Self::Bottom(_)
            | Self::Deferred { .. }
            | Self::Bool(None)
            | Self::Int(None)
            | Self::Float(None)
            | Self::Number
            | Self::String(None)
            | Self::Bytes(None)
            | Self::Bound { .. }
            | Self::Disjunction { .. }
            | Self::Validator { .. } => false,
        }
    }

    #[inline]
    fn as_bool(&self) -> Option<bool> {
        match self.unannotated() {
            Self::Bool(b) => *b,
            _ => None,
        }
    }

    #[inline]
    fn as_int(&self) -> Option<&CueInt> {
        match self.unannotated() {
            Self::Int(Some(i)) => Some(i),
            _ => None,
        }
    }

    #[inline]
    fn as_float(&self) -> Option<&CueFloat> {
        match self.unannotated() {
            Self::Float(Some(f)) => Some(f),
            _ => None,
        }
    }

    #[inline]
    fn as_str(&self) -> Option<&str> {
        match self.unannotated() {
            Self::String(Some(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    #[inline]
    fn as_bytes(&self) -> Option<&[u8]> {
        match self.unannotated() {
            Self::Bytes(Some(b)) => Some(b.as_slice()),
            _ => None,
        }
    }

    #[inline]
    fn bottom_info(&self) -> Option<BottomInfo<'_>> {
        match self.unannotated() {
            Self::Bottom(b) => Some(b.as_info()),
            Self::Deferred { error, .. } => Some(error.as_info()),
            _ => None,
        }
    }

    fn incomplete_expression(&self) -> Option<IncompleteExpression<'_>> {
        if let Self::Deferred {
            expression,
            conjunct,
            ellipsis,
            ..
        } = self.unannotated()
        {
            return Some(IncompleteExpression {
                expression,
                conjunct: conjunct.as_deref().map(|v| v as &dyn ValueView),
                ellipsis: ellipsis.as_deref(),
            });
        }
        None
    }

    fn pending_fields(&self) -> Option<BottomInfo<'_>> {
        let Self::Struct {
            diagnostics: Some(diags),
            ..
        } = self.unannotated()
        else {
            return None;
        };
        Some(diags.pending.as_ref()?.as_info())
    }

    fn field_documentation(&self, index: usize) -> Option<&FieldDoc> {
        let Self::Struct {
            diagnostics: Some(diags),
            ..
        } = self.unannotated()
        else {
            return None;
        };
        let i = diags.docs.binary_search_by_key(&index, |&(i, _)| i).ok()?;
        Some(&diags.docs[i].1)
    }

    fn input_origins(&self) -> &[Span] {
        match self.unannotated() {
            Self::Struct {
                diagnostics: Some(meta),
                ..
            } => &meta.input_origins,
            _ => &[],
        }
    }

    #[inline]
    fn incomplete_field_span(&self, index: usize) -> Option<Span> {
        let Self::Struct {
            diagnostics: Some(diags),
            ..
        } = self.unannotated()
        else {
            return None;
        };
        let entry = diags
            .incomplete
            .binary_search_by_key(&index, |&(i, _)| i)
            .ok()?;
        Some(diags.incomplete[entry].1)
    }

    #[inline]
    fn struct_len(&self) -> usize {
        match self.unannotated() {
            Self::Struct { fields, .. } => fields.len(),
            _ => 0,
        }
    }

    #[inline]
    fn struct_field(&self, index: usize) -> Option<(FieldInfo, &dyn ValueView)> {
        self.struct_field_ref(index)
            .map(|(info, value)| (info.into_owned(), value))
    }

    #[inline]
    fn struct_field_ref(
        &self,
        index: usize,
    ) -> Option<(std::borrow::Cow<'_, FieldInfo>, &dyn ValueView)> {
        match self.unannotated() {
            Self::Struct { fields, .. } => fields.get(index).map(|(info, val)| {
                (
                    std::borrow::Cow::Borrowed(info),
                    val.as_ref() as &dyn ValueView,
                )
            }),
            _ => None,
        }
    }

    #[inline]
    fn lookup_field(&self, name: &str) -> Option<&dyn ValueView> {
        if let Self::Annotated { definitions, .. } = self
            && let Some((_, value)) = definitions.iter().find(|(label, _)| label == name)
        {
            return Some(value.as_ref());
        }
        match self.unannotated() {
            Self::Struct {
                fields,
                field_index,
                ..
            } => {
                if let Some(map) = field_index {
                    map.get(name)
                        .and_then(|&idx| fields.get(idx))
                        .map(|(_, val)| val.as_ref() as &dyn ValueView)
                } else {
                    fields
                        .iter()
                        .find(|(info, _)| info.label == name)
                        .map(|(_, val)| val.as_ref() as &dyn ValueView)
                }
            }
            _ => None,
        }
    }

    #[inline]
    fn struct_attrs(&self) -> &[Attr] {
        match self {
            Self::Struct { attrs, .. } | Self::Annotated { attrs, .. } => attrs,
            _ => &[],
        }
    }

    #[inline]
    fn struct_is_closed(&self) -> bool {
        match self.unannotated() {
            Self::Struct { is_closed, .. } => *is_closed,
            _ => false,
        }
    }

    #[inline]
    fn pattern_constraint_len(&self) -> usize {
        match self.unannotated() {
            Self::Struct { patterns, .. } => patterns.len(),
            _ => 0,
        }
    }

    #[inline]
    fn pattern_constraint(&self, index: usize) -> Option<(&dyn ValueView, &dyn ValueView)> {
        match self.unannotated() {
            Self::Struct { patterns, .. } => patterns
                .get(index)
                .map(|(p, v)| (p.as_ref() as &dyn ValueView, v.as_ref() as &dyn ValueView)),
            _ => None,
        }
    }

    #[inline]
    fn list_len(&self) -> usize {
        match self.unannotated() {
            Self::List { elems, .. } => elems.len(),
            _ => 0,
        }
    }

    #[inline]
    fn list_elem(&self, index: usize) -> Option<&dyn ValueView> {
        match self.unannotated() {
            Self::List { elems, .. } => elems.get(index).map(|v| v.as_ref() as &dyn ValueView),
            _ => None,
        }
    }

    #[inline]
    fn list_is_open(&self) -> bool {
        match self.unannotated() {
            Self::List { is_open, .. } => *is_open,
            _ => false,
        }
    }

    #[inline]
    fn has_close_constraint(&self) -> bool {
        match self.unannotated() {
            Self::Struct {
                has_close_constraint,
                ..
            } => *has_close_constraint,
            Self::List {
                closed_by_definition,
                ..
            } => *closed_by_definition,
            _ => false,
        }
    }

    #[inline]
    fn list_open_elem(&self) -> Option<&dyn ValueView> {
        match self.unannotated() {
            Self::List { open_elem, .. } => {
                open_elem.as_ref().map(|v| v.as_ref() as &dyn ValueView)
            }
            _ => None,
        }
    }

    #[inline]
    fn bound_len(&self) -> usize {
        match self.unannotated() {
            Self::Bound { bounds } | Self::Validator { bounds, .. } => bounds.len(),
            _ => 0,
        }
    }

    #[inline]
    fn bound_at(&self, index: usize) -> Option<(BoundOp, &dyn ValueView)> {
        match self.unannotated() {
            Self::Bound { bounds } | Self::Validator { bounds, .. } => bounds
                .get(index)
                .map(|(op, val)| (*op, val.as_ref() as &dyn ValueView)),
            _ => None,
        }
    }

    #[inline]
    fn disjunction_len(&self) -> usize {
        match self.unannotated() {
            Self::Disjunction { variants, .. } => variants.len(),
            _ => 0,
        }
    }

    #[inline]
    fn disjunction_variant(&self, index: usize) -> Option<(bool, &dyn ValueView)> {
        match self.unannotated() {
            Self::Disjunction { variants, .. } => variants
                .get(index)
                .map(|(def, v)| (*def, v.as_ref() as &dyn ValueView)),
            _ => None,
        }
    }

    #[inline]
    fn default_view(&self) -> Option<&dyn ValueView> {
        match self.unannotated() {
            Self::Disjunction { default_node, .. } => {
                default_node.as_ref().map(|v| v.as_ref() as &dyn ValueView)
            }
            _ => None,
        }
    }

    #[inline]
    fn shared_validator(&self) -> Option<&Arc<dyn ValidatorConstraint>> {
        match self.unannotated() {
            Self::Validator { constraint, .. } => Some(constraint),
            _ => None,
        }
    }
}

/// Borrowed [`ValueView`] handle wrapping an [`EvalNode`].
#[derive(Copy, Clone, Debug)]
pub struct EvalValueView<'a> {
    node: &'a EvalNode,
}

impl<'a> EvalValueView<'a> {
    #[inline]
    pub const fn new(node: &'a EvalNode) -> Self {
        Self { node }
    }

    #[inline]
    pub const fn inner(self) -> &'a EvalNode {
        self.node
    }
}

impl ValueView for EvalValueView<'_> {
    #[inline]
    fn kind(&self) -> ValueKind {
        self.node.kind()
    }
    #[inline]
    fn is_concrete(&self) -> bool {
        self.node.is_concrete()
    }
    #[inline]
    fn as_bool(&self) -> Option<bool> {
        self.node.as_bool()
    }
    #[inline]
    fn as_int(&self) -> Option<&CueInt> {
        self.node.as_int()
    }
    #[inline]
    fn as_float(&self) -> Option<&CueFloat> {
        self.node.as_float()
    }
    #[inline]
    fn as_str(&self) -> Option<&str> {
        self.node.as_str()
    }
    #[inline]
    fn as_bytes(&self) -> Option<&[u8]> {
        self.node.as_bytes()
    }
    #[inline]
    fn bottom_info(&self) -> Option<BottomInfo<'_>> {
        self.node.bottom_info()
    }
    #[inline]
    fn incomplete_expression(&self) -> Option<IncompleteExpression<'_>> {
        self.node.incomplete_expression()
    }
    #[inline]
    fn pending_fields(&self) -> Option<BottomInfo<'_>> {
        self.node.pending_fields()
    }

    fn input_origins(&self) -> &[Span] {
        self.node.input_origins()
    }
    #[inline]
    fn incomplete_field_span(&self, index: usize) -> Option<Span> {
        self.node.incomplete_field_span(index)
    }

    fn field_documentation(&self, index: usize) -> Option<&FieldDoc> {
        self.node.field_documentation(index)
    }
    #[inline]
    fn struct_len(&self) -> usize {
        self.node.struct_len()
    }
    #[inline]
    fn struct_field(&self, index: usize) -> Option<(FieldInfo, &dyn ValueView)> {
        self.struct_field_ref(index)
            .map(|(info, value)| (info.into_owned(), value))
    }

    #[inline]
    fn struct_field_ref(
        &self,
        index: usize,
    ) -> Option<(std::borrow::Cow<'_, FieldInfo>, &dyn ValueView)> {
        self.node.struct_field_ref(index)
    }
    #[inline]
    fn lookup_field(&self, name: &str) -> Option<&dyn ValueView> {
        self.node.lookup_field(name)
    }
    #[inline]
    fn struct_attrs(&self) -> &[Attr] {
        self.node.struct_attrs()
    }
    #[inline]
    fn struct_is_closed(&self) -> bool {
        self.node.struct_is_closed()
    }
    #[inline]
    fn pattern_constraint_len(&self) -> usize {
        self.node.pattern_constraint_len()
    }
    #[inline]
    fn pattern_constraint(&self, index: usize) -> Option<(&dyn ValueView, &dyn ValueView)> {
        self.node.pattern_constraint(index)
    }
    #[inline]
    fn list_len(&self) -> usize {
        self.node.list_len()
    }
    #[inline]
    fn list_elem(&self, index: usize) -> Option<&dyn ValueView> {
        self.node.list_elem(index)
    }
    #[inline]
    fn list_is_open(&self) -> bool {
        self.node.list_is_open()
    }
    #[inline]
    fn has_close_constraint(&self) -> bool {
        self.node.has_close_constraint()
    }
    #[inline]
    fn list_open_elem(&self) -> Option<&dyn ValueView> {
        self.node.list_open_elem()
    }
    #[inline]
    fn bound_len(&self) -> usize {
        self.node.bound_len()
    }
    #[inline]
    fn bound_at(&self, index: usize) -> Option<(BoundOp, &dyn ValueView)> {
        self.node.bound_at(index)
    }
    #[inline]
    fn disjunction_len(&self) -> usize {
        self.node.disjunction_len()
    }
    #[inline]
    fn disjunction_variant(&self, index: usize) -> Option<(bool, &dyn ValueView)> {
        self.node.disjunction_variant(index)
    }
    #[inline]
    fn default_view(&self) -> Option<&dyn ValueView> {
        self.node.default_view()
    }
    #[inline]
    fn shared_validator(&self) -> Option<&Arc<dyn ValidatorConstraint>> {
        self.node.shared_validator()
    }
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub path: String,
    pub span: Span,
    pub shared_path: Option<String>,
}

/// Complete evaluated CUE value returned by [`crate::CueEvaluator`] / [`crate::EvalSession`],
/// directly implementing [`ValueView`] with zero cloning when inspected by `rscue-export` or `rscue-stdlib`.
#[derive(Clone, Debug)]
pub struct EvaluatedValue {
    root: Arc<EvalNode>,
    diagnostics: Arc<[Diagnostic]>,
    selection: Option<Arc<Selection>>,
}

impl EvaluatedValue {
    pub fn new(root: Arc<EvalNode>, diagnostics: Vec<Diagnostic>) -> Self {
        Self::with_diagnostics(root, diagnostics.into())
    }

    pub(crate) fn with_diagnostics(root: Arc<EvalNode>, diagnostics: Arc<[Diagnostic]>) -> Self {
        Self {
            root,
            diagnostics,
            selection: None,
        }
    }

    pub(crate) fn with_selection(mut self, selection: Option<Selection>) -> Self {
        self.selection = selection.map(Arc::new);
        self
    }

    /// Original path and source location for a value selected by a field or
    /// constant index expression. Computed expressions have no unique origin.
    pub fn selection(&self) -> Option<(&str, Span)> {
        self.selection.as_deref().map(|s| (s.path.as_str(), s.span))
    }

    /// Path to the original declaration when a selection shares a value
    /// through one or more direct references. Use it for conflicting values.
    /// Incompleteness belongs at the path returned by [Self::selection].
    pub fn shared_path(&self) -> Option<&str> {
        self.selection.as_deref()?.shared_path.as_deref()
    }

    /// Place this value under one field without copying or re-evaluating it.
    #[must_use]
    pub fn under_field(self, field: FieldInfo) -> Self {
        let root = EvalNode::Struct {
            fields: vec![(field, self.root)],
            field_index: None,
            diagnostics: None,
            patterns: Vec::new(),
            attrs: Vec::new(),
            is_closed: false,
            has_close_constraint: false,
        };
        Self::with_diagnostics(Arc::new(root), self.diagnostics)
    }

    #[inline]
    pub fn as_view(&self) -> EvalValueView<'_> {
        EvalValueView::new(&self.root)
    }

    #[inline]
    pub fn root_node(&self) -> &EvalNode {
        &self.root
    }

    #[inline]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    #[inline]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == rscue_core::Severity::Error)
            || self.has_value_errors()
    }

    pub(crate) fn has_value_errors(&self) -> bool {
        self.visit_errors(|_| true)
    }

    /// Collect hard bottoms from non-optional fields, elements and selected defaults.
    pub fn collect_errors(&self) -> Vec<BottomInfo<'_>> {
        let mut errors = Vec::new();
        self.visit_errors(|mut error| {
            // Preserve the standalone message expected by library callers.
            // Traversal-based renderers instead join the relative path to
            // their own prefix using ValueView::bottom_info.
            if let Some(path) = error.relative_path.take() {
                error.message = format!("{path}: {}", error.message).into();
            }
            errors.push(error);
            false
        });
        errors
    }

    // Keep traversal iterative for deep DAGs and stop at the first match for predicates.
    fn visit_errors<'a>(&'a self, mut stop: impl FnMut(BottomInfo<'a>) -> bool) -> bool {
        let mut stack = vec![self.root.as_ref()];
        let mut visited = FxHashSet::default();
        while let Some(node) = stack.pop() {
            let node = node.unannotated();
            match node {
                EvalNode::Bottom(b) if !b.kind.is_unresolved() => {
                    if stop(b.as_info()) {
                        return true;
                    }
                }
                EvalNode::Struct { fields, .. } if visited.insert(std::ptr::from_ref(node)) => {
                    stack.extend(
                        fields
                            .iter()
                            .rev()
                            .filter(|(info, _)| !info.is_optional)
                            .map(|(_, child)| child.as_ref()),
                    );
                }
                EvalNode::List { elems, .. } if visited.insert(std::ptr::from_ref(node)) => {
                    stack.extend(elems.iter().rev().map(AsRef::as_ref));
                }
                EvalNode::Disjunction {
                    default_node: Some(def),
                    ..
                } if visited.insert(std::ptr::from_ref(node)) => stack.push(def.as_ref()),
                _ => {}
            }
        }
        false
    }
}

impl ValueView for EvaluatedValue {
    #[inline]
    fn kind(&self) -> ValueKind {
        self.root.kind()
    }
    #[inline]
    fn is_concrete(&self) -> bool {
        self.root.is_concrete()
    }
    #[inline]
    fn as_bool(&self) -> Option<bool> {
        self.root.as_bool()
    }
    #[inline]
    fn as_int(&self) -> Option<&CueInt> {
        self.root.as_int()
    }
    #[inline]
    fn as_float(&self) -> Option<&CueFloat> {
        self.root.as_float()
    }
    #[inline]
    fn as_str(&self) -> Option<&str> {
        self.root.as_str()
    }
    #[inline]
    fn as_bytes(&self) -> Option<&[u8]> {
        self.root.as_bytes()
    }
    #[inline]
    fn bottom_info(&self) -> Option<BottomInfo<'_>> {
        self.root.bottom_info()
    }
    #[inline]
    fn incomplete_expression(&self) -> Option<IncompleteExpression<'_>> {
        self.root.incomplete_expression()
    }
    #[inline]
    fn pending_fields(&self) -> Option<BottomInfo<'_>> {
        self.root.pending_fields()
    }

    fn input_origins(&self) -> &[Span] {
        self.root.input_origins()
    }
    #[inline]
    fn incomplete_field_span(&self, index: usize) -> Option<Span> {
        self.root.incomplete_field_span(index)
    }

    fn field_documentation(&self, index: usize) -> Option<&FieldDoc> {
        self.root.field_documentation(index)
    }
    #[inline]
    fn struct_len(&self) -> usize {
        self.root.struct_len()
    }
    #[inline]
    fn struct_field(&self, index: usize) -> Option<(FieldInfo, &dyn ValueView)> {
        self.struct_field_ref(index)
            .map(|(info, value)| (info.into_owned(), value))
    }

    #[inline]
    fn struct_field_ref(
        &self,
        index: usize,
    ) -> Option<(std::borrow::Cow<'_, FieldInfo>, &dyn ValueView)> {
        self.root.struct_field_ref(index)
    }
    #[inline]
    fn lookup_field(&self, name: &str) -> Option<&dyn ValueView> {
        self.root.lookup_field(name)
    }
    #[inline]
    fn struct_attrs(&self) -> &[Attr] {
        self.root.struct_attrs()
    }
    #[inline]
    fn struct_is_closed(&self) -> bool {
        self.root.struct_is_closed()
    }
    #[inline]
    fn pattern_constraint_len(&self) -> usize {
        self.root.pattern_constraint_len()
    }
    #[inline]
    fn pattern_constraint(&self, index: usize) -> Option<(&dyn ValueView, &dyn ValueView)> {
        self.root.pattern_constraint(index)
    }
    #[inline]
    fn list_len(&self) -> usize {
        self.root.list_len()
    }
    #[inline]
    fn list_elem(&self, index: usize) -> Option<&dyn ValueView> {
        self.root.list_elem(index)
    }
    #[inline]
    fn list_is_open(&self) -> bool {
        self.root.list_is_open()
    }
    #[inline]
    fn has_close_constraint(&self) -> bool {
        self.root.has_close_constraint()
    }
    #[inline]
    fn list_open_elem(&self) -> Option<&dyn ValueView> {
        self.root.list_open_elem()
    }
    #[inline]
    fn bound_len(&self) -> usize {
        self.root.bound_len()
    }
    #[inline]
    fn bound_at(&self, index: usize) -> Option<(BoundOp, &dyn ValueView)> {
        self.root.bound_at(index)
    }
    #[inline]
    fn disjunction_len(&self) -> usize {
        self.root.disjunction_len()
    }
    #[inline]
    fn disjunction_variant(&self, index: usize) -> Option<(bool, &dyn ValueView)> {
        self.root.disjunction_variant(index)
    }
    #[inline]
    fn default_view(&self) -> Option<&dyn ValueView> {
        self.root.default_view()
    }
    #[inline]
    fn shared_validator(&self) -> Option<&Arc<dyn ValidatorConstraint>> {
        self.root.shared_validator()
    }
}

/// Converts a finalized `VertexId` in `EvalArena` into a memoized [`Arc<EvalNode>`] DAG.
pub fn freeze_vertex(
    id: VertexId,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
) -> Arc<EvalNode> {
    freeze_vertex_impl(id, arena, interner, memo, false, None)
}

/// Like [`freeze_vertex`], but only keeps what data exporters (JSON/YAML/text) and export
/// validation inspect: optional-field values are replaced with `_` and struct pattern
/// constraints are dropped. Field metadata (labels, optionality) is preserved.
///
/// `memo` must not be shared with [`freeze_vertex`] calls.
pub fn freeze_vertex_for_export(
    id: VertexId,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
) -> Arc<EvalNode> {
    freeze_vertex_impl(id, arena, interner, memo, true, None)
}

pub fn freeze_value(
    val: &VertexValue,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
) -> Arc<EvalNode> {
    freeze_value_impl(val, arena, interner, memo, false, None)
}

/// A session can retain locations and unevaluated list tail expressions.
#[derive(Clone, Copy)]
struct Origin<'a> {
    hir: &'a HirArena,
    sources: Option<&'a dyn rscue_core::DynSourceMap>,
    docs: &'a crate::session::FieldDocs,
}

impl Origin<'_> {
    fn ellipsis(self, value: &VertexValue, arena: &EvalArena) -> Option<Box<str>> {
        match value {
            VertexValue::Struct(st) if st.has_ellipsis => Some("".into()),
            VertexValue::List(list) => {
                // Materialization only visits actual list elements. Evaluating
                // a schema tail here could unroll a recursive type indefinitely.
                let tail = arena.vertex(list.open_elem?);
                let parts: Vec<_> = tail
                    .conjuncts
                    .iter()
                    .filter_map(|conj| {
                        let ConjunctSource::Expr(expr) = conj.source else {
                            return None;
                        };
                        self.sources?.dyn_slice(self.hir.expr(expr).span())
                    })
                    .collect();
                Some(parts.join(" & ").into())
            }
            _ => None,
        }
    }
}

pub(crate) fn freeze_evaluated<R>(
    id: VertexId,
    state: &crate::engine::EngineState<'_, R>,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    export_only: bool,
    docs: &crate::session::FieldDocs,
) -> Arc<EvalNode> {
    let origin = Origin {
        hir: state.hir,
        docs,
        sources: state.sources,
    };
    freeze_vertex_impl(
        id,
        &state.arena,
        state.hir.interner(),
        memo,
        export_only,
        Some(origin),
    )
}

fn freeze_vertex_impl(
    id: VertexId,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    export_only: bool,
    origin: Option<Origin<'_>>,
) -> Arc<EvalNode> {
    if let Some(cached) = memo.get(&id) {
        return Arc::clone(cached);
    }
    // Insert temporary placeholder to guard against unexpected cycles during freezing.
    let placeholder = Arc::new(EvalNode::Top);
    memo.insert(id, placeholder);

    let vertex = arena.vertex(id);
    let node = if vertex.state == EvalState::Unstarted && vertex.conjuncts.is_empty() {
        Arc::new(EvalNode::Top)
    } else if !export_only
        && let VertexValue::Bottom(b) = &vertex.value
        && b.kind == BottomKind::Incomplete
        && !b.optional_miss
        && let Some(expression) =
            origin.and_then(|o| o.partial_expression(arena, &vertex.conjuncts))
    {
        Arc::new(EvalNode::Deferred {
            error: Box::new(b.to_bottom_data()),
            expression,
            conjunct: None,
            ellipsis: None,
        })
    } else if matches!(
        vertex.value,
        VertexValue::List(_) | VertexValue::Struct(_) | VertexValue::Disjunction(_)
    ) {
        // Freezing follows source order even when the evaluator visited
        // dependencies first. A flat map can contain a long acyclic path
        // through sibling lists. Memoization only cuts off repeat visits.
        crate::engine::with_stack_space(|| {
            freeze_value_impl(&vertex.value, arena, interner, memo, export_only, origin)
        })
    } else {
        freeze_value_impl(&vertex.value, arena, interner, memo, export_only, origin)
    };
    memo.insert(id, Arc::clone(&node));
    node
}

fn freeze_value_impl(
    val: &VertexValue,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    export_only: bool,
    origin: Option<Origin<'_>>,
) -> Arc<EvalNode> {
    if let Some(error) = crate::schema_match::pending_error(val) {
        if export_only || origin.is_none() {
            return Arc::new(EvalNode::Bottom(error.to_bottom_data()));
        }
        let validators = match val {
            VertexValue::Struct(st) => &st.validators,
            VertexValue::List(list) => &list.validators,
            _ => unreachable!("only composite values retain validators"),
        };
        let expression = validators
            .iter()
            .map(|v| v.describe())
            .collect::<Vec<_>>()
            .join(" & ");
        let value = freeze_contents(val, arena, interner, memo, export_only, origin);
        return Arc::new(EvalNode::Deferred {
            error: Box::new(error.to_bottom_data()),
            expression: expression.into(),
            conjunct: Some(value),
            ellipsis: origin.and_then(|o| o.ellipsis(val, arena)),
        });
    }
    freeze_contents(val, arena, interner, memo, export_only, origin)
}

fn freeze_contents(
    val: &VertexValue,
    arena: &EvalArena,
    interner: &FxInterner,
    memo: &mut FxHashMap<VertexId, Arc<EvalNode>>,
    export_only: bool,
    origin: Option<Origin<'_>>,
) -> Arc<EvalNode> {
    let node = match val {
        VertexValue::Top => EvalNode::Top,
        VertexValue::Bottom(b) => EvalNode::Bottom(b.to_bottom_data()),
        VertexValue::Null => EvalNode::Null,
        VertexValue::Bool(b) => EvalNode::Bool(*b),
        VertexValue::Int {
            concrete,
            bounds,
            validators,
        } => {
            if let Some(i) = concrete {
                EvalNode::Int(Some(i.clone()))
            } else if bounds.is_empty() && validators.is_empty() {
                EvalNode::Int(None)
            } else {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Int,
                    bounds,
                    validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::Float {
            concrete,
            bounds,
            validators,
        } => {
            if let Some(f) = concrete {
                EvalNode::Float(Some(f.clone()))
            } else if bounds.is_empty() && validators.is_empty() {
                EvalNode::Float(None)
            } else {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Float,
                    bounds,
                    validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::Number { bounds, validators } => {
            if bounds.is_empty() && validators.is_empty() {
                EvalNode::Number
            } else if validators.is_empty() {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                EvalNode::Bound {
                    bounds: bound_nodes,
                }
            } else {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Number,
                    bounds,
                    validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::String {
            concrete,
            bounds,
            validators,
        } => {
            if let Some(s) = concrete {
                EvalNode::String(Some(s.clone()))
            } else if bounds.is_empty() && validators.is_empty() {
                EvalNode::String(None)
            } else {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::String,
                    bounds,
                    validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::Bytes {
            concrete,
            bounds,
            validators,
        } => {
            if let Some(b) = concrete {
                EvalNode::Bytes(Some(b.clone()))
            } else if bounds.is_empty() && validators.is_empty() {
                EvalNode::Bytes(None)
            } else {
                let bound_nodes = bounds
                    .iter()
                    .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                    .collect();
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Bytes,
                    bounds,
                    validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::Struct(st) => {
            if let Some(scalar) = &st.embedded_scalar {
                if let Some(b) = crate::lattice::extract_first_hard_bottom(val, arena) {
                    return Arc::new(EvalNode::Bottom(b.to_bottom_data()));
                }
                let value = freeze_value_impl(scalar, arena, interner, memo, export_only, origin);
                let mut definitions = Vec::new();
                if !export_only {
                    for field in &st.fields {
                        if field.label.is_definition()
                            && arena.vertex(field.value).state != EvalState::Unstarted
                        {
                            definitions.push((
                                interner.resolve(field.label).to_string(),
                                freeze_vertex_impl(
                                    field.value,
                                    arena,
                                    interner,
                                    memo,
                                    false,
                                    origin,
                                ),
                            ));
                        }
                    }
                }
                if st.attrs.is_empty() && definitions.is_empty() {
                    return value;
                }
                return Arc::new(EvalNode::Annotated {
                    attrs: st.attrs.clone(),
                    definitions,
                    value,
                });
            }
            let mut fields = Vec::with_capacity(st.fields.len());
            let mut field_index = if !export_only && st.fields.len() > 8 {
                Some(FxHashMap::with_capacity_and_hasher(
                    st.fields.len(),
                    Default::default(),
                ))
            } else {
                None
            };
            let order = if st.export_order.len() != st.fields.len() {
                st.compute_export_order(interner)
            } else {
                Vec::new()
            };
            let iter_order = if order.is_empty() {
                &st.export_order
            } else {
                &order
            };
            let mut incomplete = Vec::new();
            let mut docs = Vec::new();
            let top_node = export_only.then(|| Arc::new(EvalNode::Top));
            for (idx, slot) in st.iter_export_fields_with(iter_order).enumerate() {
                let label_str = interner.resolve(slot.label).to_string();
                let kind = slot.label.kind();
                let is_optional = slot.constraint == FieldConstraint::Optional;
                let is_definition = kind.is_definition();
                let is_hidden = kind.is_hidden();
                if let Some(ref mut map) = field_index {
                    map.entry(label_str.clone()).or_insert(idx);
                }
                let info = FieldInfo {
                    label: label_str,
                    label_id: Some(slot.label),
                    label_kind: kind,
                    is_optional,
                    is_required: slot.constraint == FieldConstraint::Required,
                    is_definition,
                    is_hidden,
                    // YAML export uses field and declaration attributes even
                    // when optional fields and constraints are omitted.
                    attrs: slot.attrs.iter().map(|a| (**a).clone()).collect(),
                };
                let child = if let Some(ref top) = top_node
                    && (info.is_optional
                        || ((is_definition || is_hidden)
                            && (arena.vertex(slot.value).mat_flags
                                & crate::graph::MAT_NO_HARD_BOTTOM)
                                != 0))
                {
                    Arc::clone(top)
                } else {
                    freeze_vertex_impl(slot.value, arena, interner, memo, export_only, origin)
                };
                if let Some(origin) = origin
                    && let Some(doc) = origin.docs.for_field(arena, slot.value)
                {
                    docs.push((fields.len(), doc));
                }
                if let Some(origin) = origin
                    && !is_optional
                    && !is_definition
                    && !is_hidden
                    && (info.is_required
                        || matches!(
                            child.as_ref(),
                            EvalNode::Top
                                | EvalNode::Number
                                | EvalNode::Bool(None)
                                | EvalNode::Int(None)
                                | EvalNode::Float(None)
                                | EvalNode::String(None)
                                | EvalNode::Bytes(None)
                                | EvalNode::Bound { .. }
                                | EvalNode::Validator { .. }
                                | EvalNode::Disjunction {
                                    default_node: None,
                                    ..
                                }
                        ))
                {
                    let v = arena.vertex(slot.value);
                    let origin = if info.is_required {
                        v.span
                    } else {
                        v.conjuncts
                            .iter()
                            .find_map(|c| match c.source {
                                ConjunctSource::Expr(expr) => Some(origin.hir.expr(expr).span()),
                                _ => None,
                            })
                            .unwrap_or(v.span)
                    };
                    if !origin.is_dummy() {
                        incomplete.push((fields.len(), origin));
                    }
                }
                fields.push((info, child));
            }
            let pattern_count = if export_only { 0 } else { st.patterns.len() };
            let mut patterns = Vec::with_capacity(pattern_count);
            for pat in &st.patterns[..pattern_count] {
                let pat_node = freeze_vertex(pat.pattern, arena, interner, memo);
                let val_node = Arc::new(EvalNode::Top);
                patterns.push((pat_node, val_node));
            }
            let input_origins = if !incomplete.is_empty()
                && let Some(origin) = origin
                && let Some(sources) = origin.sources
            {
                st.origin_structs
                    .iter()
                    .filter_map(|&id| {
                        let span = origin.hir.hir_struct(id).span;
                        sources.dyn_file(span.file)?.is_embedded().then_some(span)
                    })
                    .collect::<Box<[_]>>()
            } else {
                Box::default()
            };
            EvalNode::Struct {
                fields,
                field_index,
                diagnostics: (!docs.is_empty()
                    || !incomplete.is_empty()
                    || st.pending_fields.is_some())
                .then(|| {
                    Arc::new(StructDiagnostics {
                        pending: st.pending_fields.clone(),
                        input_origins,
                        incomplete,
                        docs,
                    })
                }),
                patterns,
                attrs: st.attrs.clone(),
                is_closed: st.is_closed && !st.has_ellipsis,
                has_close_constraint: st.is_closed,
            }
        }
        VertexValue::List(list) => {
            let elems = list
                .elems
                .iter()
                .map(|&eid| freeze_vertex_impl(eid, arena, interner, memo, export_only, origin))
                .collect();
            let open_elem = list
                .open_elem
                .map(|oe| freeze_vertex_impl(oe, arena, interner, memo, export_only, origin));
            EvalNode::List {
                elems,
                is_open: list.is_open && list.open_elem.is_some(),
                closed_by_definition: list.closed_by_definition,
                open_elem,
            }
        }
        VertexValue::Bound(bdata) => {
            let bound_nodes = bdata
                .constraints
                .iter()
                .map(|b| (b.op, EvalNode::bound_rhs_to_node(&b.rhs, arena, interner, memo)))
                .collect();
            if bdata.validators.is_empty() {
                EvalNode::Bound {
                    bounds: bound_nodes,
                }
            } else {
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Any,
                    &bdata.constraints,
                    &bdata.validators,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: bound_nodes,
                }
            }
        }
        VertexValue::Disjunction(disj) => {
            let variants = disj
                .variants
                .iter()
                .map(|b| {
                    (
                        b.is_default,
                        freeze_vertex_impl(b.vertex, arena, interner, memo, export_only, origin),
                    )
                })
                .collect();
            let default_node = disj
                .default_vertex
                .map(|dv| freeze_vertex_impl(dv, arena, interner, memo, export_only, origin));
            EvalNode::Disjunction {
                variants,
                default_node,
            }
        }
        VertexValue::Validator(vs) => {
            if vs.len() == 1 {
                EvalNode::Validator {
                    constraint: Arc::clone(&vs[0]),
                    bounds: Vec::new(),
                }
            } else {
                let constraint = Arc::new(CompositeConstraint::from_parts(
                    BaseKindConstraint::Any,
                    &[],
                    vs,
                    arena,
                    interner,
                    memo,
                ));
                EvalNode::Validator {
                    constraint,
                    bounds: Vec::new(),
                }
            }
        }
        VertexValue::Builtin(crate::graph::BuiltinTarget::StdlibFn(b)) => {
            if let Some(zv) = b.zero_arg_validator() {
                EvalNode::Validator {
                    constraint: zv,
                    bounds: Vec::new(),
                }
            } else {
                let error = BottomData::new(
                    BottomKind::Incomplete,
                    "cannot export uncalled builtin function",
                );
                if export_only || origin.is_none() {
                    EvalNode::Bottom(error)
                } else {
                    EvalNode::Deferred {
                        error: Box::new(error),
                        expression: b.name().into(),
                        conjunct: None,
                        ellipsis: None,
                    }
                }
            }
        }
        VertexValue::Builtin(_) => EvalNode::Bottom(BottomData::new(
            BottomKind::Incomplete,
            "cannot export uncalled package or builtin reference",
        )),
    };
    Arc::new(node)
}

// ============================================================================
// Zero-Arc Borrowed ArenaView<'a> for In-Evaluation Stdlib Calls
// ============================================================================

/// Zero-`Arc` borrowed view over `EvalArena` used when passing values into `rscue-stdlib`.
///
/// For all scalars (`Top`, `Bottom`, `Null`, `Bool`, `Int`, `Float`, `Number`, `String`,
/// `Bytes`, `Validator`), constructs on the stack with **zero** heap allocation.
pub enum ArenaView<'a> {
    Top,
    Bottom {
        kind: BottomKind,
        message: &'a str,
        relative_path: Option<&'a str>,
        related: &'a [Span],
        group: Option<&'a rscue_core::BottomGroup>,
        span: Span,
    },
    Null,
    Bool(Option<bool>),
    Int(Option<&'a CueInt>),
    Float(Option<&'a CueFloat>),
    Number,
    String(Option<&'a str>),
    Bytes(Option<&'a [u8]>),
    Struct {
        fields: Vec<(FieldInfo, ArenaView<'a>)>,
        attrs: &'a [Attr],
        is_closed: bool,
        has_close_constraint: bool,
    },
    List {
        elems: Vec<ArenaView<'a>>,
        is_open: bool,
        closed_by_definition: bool,
        open_elem: Option<Box<ArenaView<'a>>>,
    },
    Bound {
        bounds: SmallVec<[(BoundOp, Box<ArenaView<'a>>); 4]>,
    },
    Disjunction {
        variants: SmallVec<[(bool, Box<ArenaView<'a>>); 4]>,
        default_view: Option<Box<ArenaView<'a>>>,
    },
    Validator(&'a Arc<dyn ValidatorConstraint>),
    OwnedNode(Arc<EvalNode>),
}

impl<'a> ArenaView<'a> {
    /// Builds a zero-`Arc` borrowed [`ArenaView`] from a [`VertexId`].
    pub fn from_vertex(id: VertexId, arena: &'a EvalArena, interner: &'a FxInterner) -> Self {
        Self::from_value(&arena.vertex(id).value, arena, interner)
    }

    pub fn from_value(
        val: &'a VertexValue,
        arena: &'a EvalArena,
        interner: &'a FxInterner,
    ) -> Self {
        match val {
            VertexValue::Top => Self::Top,
            VertexValue::Bottom(b) => Self::Bottom {
                kind: b.kind,
                message: &b.message,
                relative_path: b.relative_path(),
                related: b.related(),
                group: b.group(),
                span: b.span,
            },
            VertexValue::Null => Self::Null,
            VertexValue::Bool(b) => Self::Bool(*b),
            VertexValue::Int {
                concrete: Some(i), ..
            } => Self::Int(Some(i)),
            VertexValue::Int {
                concrete: None,
                bounds,
                validators,
            } => {
                if bounds.is_empty() && validators.is_empty() {
                    Self::Int(None)
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::Float {
                concrete: Some(f), ..
            } => Self::Float(Some(f)),
            VertexValue::Float {
                concrete: None,
                bounds,
                validators,
            } => {
                if bounds.is_empty() && validators.is_empty() {
                    Self::Float(None)
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::Number { bounds, validators } => {
                if bounds.is_empty() && validators.is_empty() {
                    Self::Number
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::String {
                concrete: Some(s), ..
            } => Self::String(Some(s.as_str())),
            VertexValue::String {
                concrete: None,
                bounds,
                validators,
            } => {
                if bounds.is_empty() && validators.is_empty() {
                    Self::String(None)
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::Bytes {
                concrete: Some(b), ..
            } => Self::Bytes(Some(b.as_slice())),
            VertexValue::Bytes {
                concrete: None,
                bounds,
                validators,
            } => {
                if bounds.is_empty() && validators.is_empty() {
                    Self::Bytes(None)
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::Struct(st) => {
                if let Some(scalar) = &st.embedded_scalar {
                    if let Some(b) = crate::lattice::extract_first_hard_bottom(val, arena) {
                        return Self::OwnedNode(Arc::new(EvalNode::Bottom(b.to_bottom_data())));
                    }
                    if st.attrs.is_empty() {
                        return Self::from_value(scalar, arena, interner);
                    }
                    return Self::OwnedNode(freeze_value(
                        val,
                        arena,
                        interner,
                        &mut FxHashMap::default(),
                    ));
                }
                if st.pending_fields.is_some() {
                    return Self::OwnedNode(freeze_value(
                        val,
                        arena,
                        interner,
                        &mut FxHashMap::default(),
                    ));
                }
                let mut fields = Vec::with_capacity(st.fields.len());
                let order = if st.export_order.len() != st.fields.len() {
                    st.compute_export_order(interner)
                } else {
                    Vec::new()
                };
                let iter_order = if order.is_empty() {
                    &st.export_order
                } else {
                    &order
                };
                for slot in st.iter_export_fields_with(iter_order) {
                    let kind = slot.label.kind();
                    let info = FieldInfo {
                        label: interner.resolve(slot.label).to_string(),
                        label_id: Some(slot.label),
                        label_kind: kind,
                        is_optional: slot.constraint == FieldConstraint::Optional,
                        is_required: slot.constraint == FieldConstraint::Required,
                        is_definition: kind.is_definition(),
                        is_hidden: kind.is_hidden(),
                        attrs: slot.attrs.iter().map(|a| (**a).clone()).collect(),
                    };
                    fields.push((info, Self::from_vertex(slot.value, arena, interner)));
                }
                Self::Struct {
                    fields,
                    attrs: &st.attrs,
                    is_closed: st.is_closed && !st.has_ellipsis,
                    has_close_constraint: st.is_closed,
                }
            }
            VertexValue::List(list) => {
                let elems = list
                    .elems
                    .iter()
                    .map(|&eid| Self::from_vertex(eid, arena, interner))
                    .collect();
                let open_elem = list
                    .open_elem
                    .map(|oe| Box::new(Self::from_vertex(oe, arena, interner)));
                Self::List {
                    elems,
                    is_open: list.is_open && list.open_elem.is_some(),
                    closed_by_definition: list.closed_by_definition,
                    open_elem,
                }
            }
            VertexValue::Bound(bdata) => {
                if !bdata.validators.is_empty() {
                    let mut memo = FxHashMap::default();
                    return Self::OwnedNode(freeze_value(val, arena, interner, &mut memo));
                }
                let bounds = bdata
                    .constraints
                    .iter()
                    .map(|b| (b.op, Box::new(Self::from_bound_rhs(&b.rhs, arena, interner))))
                    .collect();
                Self::Bound { bounds }
            }
            VertexValue::Disjunction(disj) => Self::from_disjunction(disj, arena, interner),
            VertexValue::Validator(vs) => {
                if vs.len() == 1 {
                    Self::Validator(&vs[0])
                } else {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(val, arena, interner, &mut memo))
                }
            }
            VertexValue::Builtin(crate::graph::BuiltinTarget::StdlibFn(b)) => {
                if let Some(zv) = b.zero_arg_validator() {
                    let mut memo = FxHashMap::default();
                    Self::OwnedNode(freeze_value(
                        &VertexValue::Validator(vec![zv]),
                        arena,
                        interner,
                        &mut memo,
                    ))
                } else {
                    Self::Bottom {
                        kind: BottomKind::Incomplete,
                        message: "uncalled builtin function",
                        relative_path: None,
                        related: &[],
                        group: None,
                        span: Span::dummy(),
                    }
                }
            }
            VertexValue::Builtin(_) => Self::Bottom {
                kind: BottomKind::Incomplete,
                message: "uncalled builtin reference",
                relative_path: None,
                related: &[],
                group: None,
                span: Span::dummy(),
            },
        }
    }

    fn from_disjunction(
        disj: &'a DisjunctionData,
        arena: &'a EvalArena,
        interner: &'a FxInterner,
    ) -> Self {
        let variants = disj
            .variants
            .iter()
            .map(|b| (b.is_default, Box::new(Self::from_vertex(b.vertex, arena, interner))))
            .collect();
        let default_view = disj
            .default_vertex
            .map(|dv| Box::new(Self::from_vertex(dv, arena, interner)));
        Self::Disjunction {
            variants,
            default_view,
        }
    }

    fn from_bound_rhs(
        rhs: &'a BoundRhs,
        arena: &'a EvalArena,
        interner: &'a FxInterner,
    ) -> Self {
        match rhs {
            BoundRhs::Null => Self::Null,
            BoundRhs::Bool(b) => Self::Bool(Some(*b)),
            BoundRhs::Int(i) => Self::Int(Some(i)),
            BoundRhs::Float(f) => Self::Float(Some(f)),
            BoundRhs::String(s) => Self::String(Some(s.as_str())),
            BoundRhs::Bytes(b) => Self::Bytes(Some(b.as_slice())),
            BoundRhs::Vertex(vid) => Self::from_vertex(*vid, arena, interner),
        }
    }
}

impl fmt::Debug for ArenaView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ArenaView({:?})", self.kind())
    }
}

impl ValueView for ArenaView<'_> {
    fn kind(&self) -> ValueKind {
        match self {
            Self::Top => ValueKind::Top,
            Self::Bottom { .. } => ValueKind::Bottom,
            Self::Null => ValueKind::Null,
            Self::Bool(_) => ValueKind::Bool,
            Self::Int(_) => ValueKind::Int,
            Self::Float(_) => ValueKind::Float,
            Self::Number => ValueKind::Number,
            Self::String(_) => ValueKind::String,
            Self::Bytes(_) => ValueKind::Bytes,
            Self::Struct { .. } => ValueKind::Struct,
            Self::List { .. } => ValueKind::List,
            Self::Bound { .. } => ValueKind::Bound,
            Self::Disjunction { .. } => ValueKind::Disjunction,
            Self::Validator(_) => ValueKind::Validator,
            Self::OwnedNode(n) => n.kind(),
        }
    }

    fn is_concrete(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Bool(Some(_))
            | Self::Int(Some(_))
            | Self::Float(Some(_))
            | Self::String(Some(_))
            | Self::Bytes(Some(_)) => true,
            Self::Struct { fields, .. } => fields
                .iter()
                .filter(|(info, _)| info.is_exported_data())
                .all(|(info, v)| !info.is_required && v.is_concrete()),
            Self::List { elems, is_open, .. } => {
                !is_open && elems.iter().all(ValueView::is_concrete)
            }
            Self::OwnedNode(n) => n.is_concrete(),
            _ => false,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => *b,
            Self::OwnedNode(n) => n.as_bool(),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<&CueInt> {
        match self {
            Self::Int(Some(i)) => Some(i),
            Self::OwnedNode(n) => n.as_int(),
            _ => None,
        }
    }

    fn as_float(&self) -> Option<&CueFloat> {
        match self {
            Self::Float(Some(f)) => Some(f),
            Self::OwnedNode(n) => n.as_float(),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(Some(s)) => Some(s),
            Self::OwnedNode(n) => n.as_str(),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(Some(b)) => Some(b),
            Self::OwnedNode(n) => n.as_bytes(),
            _ => None,
        }
    }

    fn bottom_info(&self) -> Option<BottomInfo<'_>> {
        match self {
            Self::Bottom {
                kind,
                message,
                relative_path,
                related,
                group,
                span,
            } => Some(BottomInfo {
                kind: *kind,
                relative_path: *relative_path,
                related,
                group: *group,
                message: std::borrow::Cow::Borrowed(message),
                span: *span,
                code: None,
            }),
            Self::OwnedNode(n) => n.bottom_info(),
            _ => None,
        }
    }

    fn pending_fields(&self) -> Option<BottomInfo<'_>> {
        match self {
            Self::OwnedNode(n) => n.pending_fields(),
            _ => None,
        }
    }

    fn struct_len(&self) -> usize {
        match self {
            Self::Struct { fields, .. } => fields.len(),
            Self::OwnedNode(n) => n.struct_len(),
            _ => 0,
        }
    }

    fn struct_field(&self, index: usize) -> Option<(FieldInfo, &dyn ValueView)> {
        self.struct_field_ref(index)
            .map(|(info, value)| (info.into_owned(), value))
    }

    #[inline]
    fn struct_field_ref(
        &self,
        index: usize,
    ) -> Option<(std::borrow::Cow<'_, FieldInfo>, &dyn ValueView)> {
        match self {
            Self::Struct { fields, .. } => fields
                .get(index)
                .map(|(info, val)| (std::borrow::Cow::Borrowed(info), val as &dyn ValueView)),
            Self::OwnedNode(n) => n.struct_field_ref(index),
            _ => None,
        }
    }

    fn struct_attrs(&self) -> &[Attr] {
        match self {
            Self::Struct { attrs, .. } => attrs,
            Self::OwnedNode(n) => n.struct_attrs(),
            _ => &[],
        }
    }

    fn struct_is_closed(&self) -> bool {
        match self {
            Self::Struct { is_closed, .. } => *is_closed,
            Self::OwnedNode(n) => n.struct_is_closed(),
            _ => false,
        }
    }

    fn list_len(&self) -> usize {
        match self {
            Self::List { elems, .. } => elems.len(),
            Self::OwnedNode(n) => n.list_len(),
            _ => 0,
        }
    }

    fn list_elem(&self, index: usize) -> Option<&dyn ValueView> {
        match self {
            Self::List { elems, .. } => elems.get(index).map(|v| v as &dyn ValueView),
            Self::OwnedNode(n) => n.list_elem(index),
            _ => None,
        }
    }

    fn list_is_open(&self) -> bool {
        match self {
            Self::List { is_open, .. } => *is_open,
            Self::OwnedNode(n) => n.list_is_open(),
            _ => false,
        }
    }

    fn has_close_constraint(&self) -> bool {
        match self {
            Self::Struct {
                has_close_constraint,
                ..
            } => *has_close_constraint,
            Self::List {
                closed_by_definition,
                ..
            } => *closed_by_definition,
            Self::OwnedNode(n) => n.has_close_constraint(),
            _ => false,
        }
    }

    fn list_open_elem(&self) -> Option<&dyn ValueView> {
        match self {
            Self::List { open_elem, .. } => open_elem.as_deref().map(|v| v as &dyn ValueView),
            Self::OwnedNode(n) => n.list_open_elem(),
            _ => None,
        }
    }

    fn bound_len(&self) -> usize {
        match self {
            Self::Bound { bounds } => bounds.len(),
            Self::OwnedNode(n) => n.bound_len(),
            _ => 0,
        }
    }

    fn bound_at(&self, index: usize) -> Option<(BoundOp, &dyn ValueView)> {
        match self {
            Self::Bound { bounds } => bounds
                .get(index)
                .map(|(op, val)| (*op, val.as_ref() as &dyn ValueView)),
            Self::OwnedNode(n) => n.bound_at(index),
            _ => None,
        }
    }

    fn disjunction_len(&self) -> usize {
        match self {
            Self::Disjunction { variants, .. } => variants.len(),
            Self::OwnedNode(n) => n.disjunction_len(),
            _ => 0,
        }
    }

    fn disjunction_variant(&self, index: usize) -> Option<(bool, &dyn ValueView)> {
        match self {
            Self::Disjunction { variants, .. } => variants
                .get(index)
                .map(|(d, v)| (*d, v.as_ref() as &dyn ValueView)),
            Self::OwnedNode(n) => n.disjunction_variant(index),
            _ => None,
        }
    }

    fn default_view(&self) -> Option<&dyn ValueView> {
        match self {
            Self::Disjunction { default_view, .. } => {
                default_view.as_deref().map(|v| v as &dyn ValueView)
            }
            Self::OwnedNode(n) => n.default_view(),
            _ => None,
        }
    }

    fn shared_validator(&self) -> Option<&Arc<dyn ValidatorConstraint>> {
        match self {
            Self::Validator(v) => Some(*v),
            Self::OwnedNode(n) => n.shared_validator(),
            _ => None,
        }
    }
}

/// Converts a [`rscue_core::MaterializedValue`] returned by `rscue-stdlib` into an arena [`VertexValue`].
pub fn materialized_to_vertex_value(
    mv: rscue_core::MaterializedValue,
    arena: &mut EvalArena,
    interner: &mut FxInterner,
    span: Span,
) -> VertexValue {
    use rscue_core::{LabelKind, MaterializedValue};
    match mv {
        MaterializedValue::Top => VertexValue::Top,
        MaterializedValue::Bottom(b) => VertexValue::Bottom(BottomPayload::new(
            b.kind,
            b.message,
            if b.span.is_dummy() { span } else { b.span },
        )),
        MaterializedValue::Null => VertexValue::Null,
        MaterializedValue::Bool(b) => VertexValue::Bool(b),
        MaterializedValue::Int(Some(i)) => VertexValue::int(i),
        MaterializedValue::Int(None) => VertexValue::int_type(),
        MaterializedValue::Float(Some(f)) => VertexValue::float(f),
        MaterializedValue::Float(None) => VertexValue::float_type(),
        MaterializedValue::Number => VertexValue::number_type(),
        MaterializedValue::String(Some(s)) => VertexValue::string(s),
        MaterializedValue::String(None) => VertexValue::string_type(),
        MaterializedValue::Bytes(Some(b)) => VertexValue::bytes(b),
        MaterializedValue::Bytes(None) => VertexValue::bytes_type(),
        MaterializedValue::Struct(ms) => {
            let mut st = crate::graph::StructData {
                has_plain_literal: true,
                ..Default::default()
            };
            for attr in ms.attrs {
                st.push_attr(attr);
            }
            for (_, (info, child_mv)) in ms.fields {
                let kind = info.label_kind;
                let lid = info
                    .label_id
                    .unwrap_or_else(|| interner.intern_label(&info.label, kind, None));
                let constraint = if info.is_optional {
                    FieldConstraint::Optional
                } else if info.is_required {
                    FieldConstraint::Required
                } else {
                    FieldConstraint::None
                };
                let child_val = materialized_to_vertex_value(child_mv, arena, interner, span);
                let child_vid = arena.alloc_val(child_val, span);
                let slot_idx = st.ensure_field(lid, constraint, || child_vid);
                for a in info.attrs {
                    st.push_field_attr(slot_idx, Arc::new(a));
                }
                let _ = kind == LabelKind::Regular;
            }
            if ms.is_closed {
                st.close(span);
            }
            VertexValue::struct_val(st)
        }
        MaterializedValue::List(ml) => {
            let elems = ml
                .elements
                .into_iter()
                .map(|elem| {
                    let ev = materialized_to_vertex_value(elem, arena, interner, span);
                    arena.alloc_val(ev, span)
                })
                .collect();
            let open_elem = ml.open_elem.map(|oe| {
                let ov = materialized_to_vertex_value(*oe, arena, interner, span);
                arena.alloc_val(ov, span)
            });
            VertexValue::list_val(crate::graph::ListData {
                elems,
                is_open: ml.is_open,
                can_reopen: false,
                closed_by_definition: false,
                open_elem,
                validators: SmallVec::new(),
            })
        }
        MaterializedValue::Bound(bounds) => {
            let mut out = SmallVec::new();
            for (op, rhs_mv) in bounds {
                let rhs_vv = materialized_to_vertex_value(rhs_mv, arena, interner, span);
                let rhs_vid = arena.alloc_val(rhs_vv.clone(), span);
                if let Some(br) = BoundRhs::from_value(&rhs_vv, Some(rhs_vid)) {
                    out.push(BoundConstraint { op, rhs: br, span });
                }
            }
            VertexValue::bound_val(crate::graph::BoundData {
                constraints: out,
                validators: SmallVec::new(),
            })
        }
        MaterializedValue::Disjunction {
            variants,
            default_index,
        } => {
            let mut branches = SmallVec::new();
            let mut default_vertex = None;
            let mut has_marked = false;
            for (idx, v) in variants.into_iter().enumerate() {
                if v.is_default {
                    has_marked = true;
                }
                let vv = materialized_to_vertex_value(v.value, arena, interner, span);
                let vid = arena.alloc_val(vv, span);
                if default_index == Some(idx) {
                    default_vertex = Some(vid);
                }
                branches.push(crate::graph::DisjunctBranch {
                    is_default: v.is_default,
                    vertex: vid,
                });
            }
            VertexValue::disj_val(DisjunctionData {
                variants: branches,
                default_vertex,
                has_marked_default: has_marked,
            })
        }
        MaterializedValue::Validator(v) => VertexValue::Validator(vec![v]),
    }
}

/// Helper to create a direct [`ArenaView`] from a [`VertexValue`] for validator calls.
#[inline]
pub fn validate_with_constraint(
    constraint: &dyn ValidatorConstraint,
    val: &VertexValue,
    arena: &EvalArena,
    interner: &FxInterner,
    span: Span,
) -> Result<(), BottomPayload> {
    let view = ArenaView::from_value(val, arena, interner);
    constraint
        .validate(&view)
        .map_err(|e| BottomPayload::new(e.kind, e.message, span))
}
