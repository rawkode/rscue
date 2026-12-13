//! Quoted field names do not introduce bindings. Turning them into
//! identifiers is safe only when no reference can start resolving to them.
use std::cmp::Reverse;

use rscue_core::{Idx, Span, StrId};
use rustc_hash::FxHashSet as Set;

use crate::{AstArena, Decl, Expr, ExprId, FieldId, FieldLabelKind, File, StringLit};

/// Return the spans that can be unquoted. Track the scopes of both
/// explicit structs and the implicit structs in chained fields.
pub(super) fn unquotable(file: &File, arena: &AstArena) -> Set<u32> {
    let mut scopes = vec![file.span];
    let mut owners = vec![0; arena.field_count()];
    let mut refs = Vec::new();
    for i in 0..arena.expr_count() {
        match arena.expr(ExprId::from_raw(i as u32)) {
            Expr::Ident(id) => refs.push(*id),
            Expr::Struct(st) => {
                for &decl in arena.decl_list(st.decls) {
                    if let Decl::Field(id) = arena.decl(decl) {
                        owners[id.index()] = scopes.len();
                    }
                }
                scopes.push(st.span);
            }
            _ => {}
        }
    }
    let mut labels = Set::default();
    let mut bindings = Set::default();
    let mut names = Set::default();
    let mut candidates = Vec::new();
    for (i, &owner) in owners.iter().enumerate() {
        let field = arena.field(FieldId::from_raw(i as u32));
        for (n, label) in arena.field_labels(field.labels).iter().enumerate() {
            let scope = if n == 0 {
                owner
            } else {
                scopes.push(Span {
                    start: label.span.start,
                    ..field.span
                });
                scopes.len() - 1
            };
            match label.kind {
                FieldLabelKind::Ident(id) => {
                    labels.insert(id.span.start);
                    bindings.insert((scope, id.name));
                }
                FieldLabelKind::String(lit) if plain(arena, lit, scope == 0) => {
                    candidates.push((scope, lit));
                    names.insert(lit.value);
                }
                _ => {}
            }
        }
    }

    if candidates.is_empty() {
        return Set::default();
    }
    // Walk identifier expressions in source order. Selector members are
    // stored as selectors, and are never references to a lexical binding.
    refs.retain(|id| names.contains(&id.name) && !labels.contains(&id.span.start));
    refs.sort_unstable_by_key(|id| id.span.start);
    let mut starts: Vec<_> = (0..scopes.len()).collect();
    starts.sort_unstable_by_key(|&i| (scopes[i].start, Reverse(scopes[i].end), i));
    let mut starts = starts.into_iter().peekable();
    let mut active = Vec::<usize>::new();
    let mut used = Set::<(usize, StrId)>::default();
    for id in refs {
        let pos = id.span.start;
        active.truncate(active.partition_point(|&i| scopes[i].end > pos));
        while let Some(i) = starts.next_if(|&i| scopes[i].start <= pos) {
            if scopes[i].end > pos {
                active.push(i);
            }
        }
        for &scope in active.iter().rev() {
            let key = (scope, id.name);
            if !used.insert(key) || bindings.contains(&key) {
                break;
            }
        }
    }
    candidates
        .into_iter()
        .filter(|(scope, lit)| !used.contains(&(*scope, lit.value)))
        .map(|(_, lit)| lit.span.start)
        .collect()
}

fn plain(arena: &AstArena, lit: StringLit, top: bool) -> bool {
    let name = arena.str(lit.value);
    if top && matches!(name, "package" | "import") {
        return false;
    }
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '$')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}
