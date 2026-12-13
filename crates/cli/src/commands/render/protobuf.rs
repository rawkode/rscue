//! Encode annotated protobuf integers without changing the values used for
//! validation. Only containers on changed paths are copied. Reused definitions
//! can occur at many places in the output, so keep their sharing intact.
use std::collections::HashMap;
use std::sync::Arc;

use rscue_core::{FieldInfo, ValueView, attributes::split_attribute_arguments};
use rscue_evaluator::EvalNode;

type Rewrites = HashMap<*const EvalNode, Option<Arc<EvalNode>>>;

pub(super) fn encode(root: &EvalNode) -> Option<Arc<EvalNode>> {
    rewrite(root, &mut HashMap::new())
}

fn quotes_integer(field: &FieldInfo) -> bool {
    field.attrs.iter().any(|attr| {
        attr.name == "protobuf"
            && matches!(
                split_attribute_arguments(&attr.body)
                    .get(1)
                    .map(|s| s.trim()),
                Some("int64" | "uint64" | "fixed64" | "sfixed64")
            )
    })
}

fn rewrite(node: &EvalNode, memo: &mut Rewrites) -> Option<Arc<EvalNode>> {
    if !matches!(
        node,
        EvalNode::Struct { .. } | EvalNode::List { .. } | EvalNode::Annotated { .. }
    ) {
        return None;
    }
    let key = std::ptr::from_ref(node);
    if let Some(cached) = memo.get(&key) {
        return cached.clone();
    }
    let replacement =
        stacker::maybe_grow(512 * 1024, 8 * 1024 * 1024, || rewrite_children(node, memo));
    memo.insert(key, replacement.clone());
    replacement
}

fn rewrite_children(node: &EvalNode, memo: &mut Rewrites) -> Option<Arc<EvalNode>> {
    let mut result = None;
    match node {
        EvalNode::Struct { fields, .. } => {
            for (index, (info, child)) in fields.iter().enumerate() {
                if !info.is_exported_data() || info.is_required {
                    continue;
                }
                let value = if let Some(n) = child.as_int()
                    && quotes_integer(info)
                {
                    Arc::new(EvalNode::String(Some(n.to_string())))
                } else if let Some(replacement) = rewrite(child, memo) {
                    replacement
                } else {
                    continue;
                };
                let EvalNode::Struct { fields, .. } = result.get_or_insert_with(|| node.clone())
                else {
                    unreachable!()
                };
                fields[index].1 = value;
            }
        }
        EvalNode::List { elems, .. } => {
            for (index, child) in elems.iter().enumerate() {
                if let Some(replacement) = rewrite(child, memo) {
                    let EvalNode::List { elems, .. } = result.get_or_insert_with(|| node.clone())
                    else {
                        unreachable!()
                    };
                    elems[index] = replacement;
                }
            }
        }
        EvalNode::Annotated {
            attrs,
            definitions,
            value,
        } => {
            result = Some(EvalNode::Annotated {
                value: rewrite(value, memo)?,
                definitions: definitions.clone(),
                attrs: attrs.clone(),
            });
        }
        _ => {}
    }
    result.map(Arc::new)
}
