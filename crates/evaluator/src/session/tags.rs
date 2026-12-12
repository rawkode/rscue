//! Check tag use over the loaded module, before lazy evaluation or selector pruning.
use super::*;
use rscue_loader::{BuildAttr, BuildExpr, ExcludeReason, parse_build_expr};
use rscue_parser::{AstArena, FieldConstraint, FieldId, File};

pub(super) fn validate(
    tags: &[TagBinding],
    loaded: &LoadResult,
    parsed: &FxHashMap<FileId, (File, AstArena)>,
) -> Result<(), EvalError> {
    if tags.is_empty() {
        return Ok(());
    }
    let mut flags = FxHashSet::default();
    let mut keys = FxHashSet::default();
    let mut seen = FxHashSet::default();
    for package in &loaded.packages {
        if package.module_version.is_some() {
            continue;
        }
        // @if(!prod) uses prod even when that file was excluded.
        for ignored in &package.ignored_files {
            if let ExcludeReason::BuildTagMismatch { expr } = &ignored.reason {
                collect(parse_build_expr(&ignored.path, expr)?, &mut flags);
            }
        }
        for file in &package.files {
            if !seen.insert(file.file_id) {
                continue;
            }
            if let Some(BuildAttr::If { expr_src, .. }) = &file.header.build_attr {
                collect(parse_build_expr(&file.path, expr_src)?, &mut flags);
            }
            let Some((_, arena)) = parsed.get(&file.file_id) else {
                continue;
            };
            for i in 0..arena.field_count() {
                let field = arena.field(FieldId::from_raw(i as u32));
                if arena
                    .field_labels(field.labels)
                    .iter()
                    .any(|label| label.constraint == FieldConstraint::Optional)
                {
                    continue;
                }
                for &id in arena.attr_list(field.attrs) {
                    let attr = arena.attr(id);
                    if arena.str(attr.name) != "tag" {
                        continue;
                    }
                    let Some(spec) = crate::eval_ops::TagSpec::parse(arena.str(attr.body)) else {
                        continue;
                    };
                    keys.insert(spec.name);
                    // Retain rscue's bare boolean flag shorthand.
                    if spec.ty == "bool" {
                        flags.insert(spec.name.to_owned());
                    }
                    flags.extend(spec.shorts().map(str::to_owned));
                }
            }
        }
    }
    for tag in tags {
        let (name, reason) = match tag {
            TagBinding::KeyValue { key, .. } if !keys.contains(key.as_str()) => {
                (key, format!("no tag for {key:?}"))
            }
            TagBinding::Flag { key } if !flags.contains(key) => {
                (key, format!("tag {key:?} not used in any file"))
            }
            _ => continue,
        };
        return Err(EvalError::InvalidTag {
            raw: name.clone(),
            reason,
        });
    }
    Ok(())
}

fn collect(expr: BuildExpr, flags: &mut FxHashSet<String>) {
    match expr {
        BuildExpr::Tag(name) => {
            flags.insert(name);
        }
        BuildExpr::Not(inner) => collect(*inner, flags),
        BuildExpr::And(a, b) | BuildExpr::Or(a, b) => {
            collect(*a, flags);
            collect(*b, flags);
        }
    }
}
