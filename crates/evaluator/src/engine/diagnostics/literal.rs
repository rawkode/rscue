//! Compact data literals for type conflicts. Work solely from syntax,
//! without evaluating lazy fields or walking references to other values.
use std::fmt::{self, Write};

use rscue_core::{
    diag::is_unquoted_field,
    encoding::{JsonEscaping, write_json_escaped},
};
use rscue_hir::{HirArena, HirExpr, HirStructId};
use rscue_parser::FieldConstraint;

use super::{VertexValue, kind_label};
use crate::lattice::type_conflict;

/// The evaluator collects structs before scalars, even when the type
/// constraint came first. Recover source order without changing evaluation.
pub(super) struct Conflict<'a> {
    values: [&'a VertexValue; 2],
    text: [Option<String>; 2],
    first: Option<usize>,
}

impl<'a> Conflict<'a> {
    pub(super) fn new(message: &str, lhs: &'a VertexValue, rhs: &'a VertexValue) -> Option<Self> {
        (kind_label(lhs) != kind_label(rhs) && message.starts_with("conflicting values "))
            .then_some(Self {
                values: [lhs, rhs],
                text: [None, None],
                first: None,
            })
    }

    pub(super) fn observe(&mut self, matches: [bool; 2], expr: &HirExpr, hir: &HirArena) {
        let i = match matches {
            [true, false] => 0,
            [false, true] => 1,
            _ => return,
        };
        self.first.get_or_insert(i);
        if matches!(
            (expr, self.values[i]),
            (HirExpr::Struct { .. }, VertexValue::Struct(_))
                | (HirExpr::List { .. }, VertexValue::List(_))
        ) {
            let mut text = Literal::default();
            if text.value(hir, expr, 0).is_ok() {
                self.text[i] = Some(text.0);
            }
        }
    }

    pub(super) fn update(self, message: &mut String, direct: [bool; 2], referenced: bool) {
        let literal = self.text.iter().any(Option::is_some);
        let first = match direct {
            [false, true] if referenced => 1,
            [true, true] if literal => self.first.unwrap_or(0),
            _ => 0,
        };
        if !literal && first == 0 {
            return;
        }
        let [a, b] = self.values;
        let [left, right] = self.text;
        *message = if first == 0 {
            type_conflict((a, left), (b, right))
        } else {
            type_conflict((b, right), (a, left))
        };
    }
}

#[derive(Default)]
struct Literal(String);

impl Write for Literal {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // A diagnostic can involve large input documents. Fall back to
        // the kind instead of copying an entire record into every error.
        if self.0.len() + text.len() > 1024 {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

impl Literal {
    fn quoted(&mut self, s: &str) -> fmt::Result {
        self.write_char('"')?;
        write_json_escaped(s, JsonEscaping::String, |chunk| self.write_str(chunk))?;
        self.write_char('"')
    }

    fn object(&mut self, hir: &HirArena, id: HirStructId, depth: usize) -> fmt::Result {
        let st = hir.hir_struct(id);
        if st.closed_hash || st.fields.len() != st.decls.len() {
            return Err(fmt::Error);
        }
        self.write_char('{')?;
        for (i, &fid) in hir.field_list(st.fields).iter().enumerate() {
            let f = hir.field(fid);
            if !f.label.is_regular()
                || f.constraint != FieldConstraint::None
                || f.conjuncts.len() != 1
            {
                return Err(fmt::Error);
            }
            if i > 0 {
                self.write_char(',')?;
            }
            let label = hir.label(f.label);
            if is_unquoted_field(label) {
                self.write_str(label)?;
            } else {
                self.quoted(label)?;
            }
            self.write_char(':')?;
            let c = hir.field_conjunct(f.conjuncts.iter().next().ok_or(fmt::Error)?);
            self.value(hir, hir.expr(c.value), depth + 1)?;
        }
        self.write_char('}')
    }

    fn value(&mut self, hir: &HirArena, expr: &HirExpr, depth: usize) -> fmt::Result {
        if depth > 32 {
            return Err(fmt::Error);
        }
        match expr {
            HirExpr::Null(_) => self.write_str("null"),
            HirExpr::Bool { value, .. } => write!(self, "{value}"),
            HirExpr::Int { value, .. } => write!(self, "{value}"),
            HirExpr::Float { value, .. } => write!(self, "{value}"),
            HirExpr::String { value, .. } => self.quoted(hir.str(*value)),
            HirExpr::Struct { struct_id, .. } => self.object(hir, *struct_id, depth),
            HirExpr::List {
                elems,
                ellipsis: None,
                closed_hash: false,
                open_by_default: false,
                ..
            } => {
                self.write_char('[')?;
                for (i, &v) in hir.expr_list(*elems).iter().enumerate() {
                    if i > 0 {
                        self.write_char(',')?;
                    }
                    self.value(hir, hir.expr(v), depth + 1)?;
                }
                self.write_char(']')
            }
            _ => Err(fmt::Error),
        }
    }
}
