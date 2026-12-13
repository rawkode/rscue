//! Experimental CUE encoding/openapi package.
use rscue_core::{
    BottomKind, DisjunctionVariant, FieldInfo, MaterializedStruct as Struct,
    MaterializedValue as Value, Span, ValidatorError, ValueKind, ValueView,
};
use rscue_export::{
    CueExporter, Exporter,
    schema::{SchemaFormat, SchemaSource, generate},
};

use crate::traits::{DefaultStdlibPackage, StdlibPackage};

/// Build the closed config schemas specified by CUE's encoding/openapi package.
pub fn build_package() -> impl StdlibPackage {
    let string = || Value::String(None);
    let required = |label| FieldInfo::regular(label).required(true);
    let optional = |label| FieldInfo::regular(label).optional(true);
    let object = || Struct::new().closed(true);
    let contact = Value::Struct(
        object()
            .with_field_info(optional("name"), string())
            .with_field_info(optional("url"), string())
            .with_field_info(optional("email"), string()),
    );
    let license = Value::Struct(
        object()
            .with_field_info(required("name"), string())
            .with_field_info(optional("url"), string()),
    );
    let info = Value::Struct(
        object()
            .with_field_info(required("title"), string())
            .with_field_info(required("version"), string())
            .with_field_info(optional("summary"), string())
            .with_field_info(optional("description"), string())
            .with_field_info(optional("termsOfService"), string())
            .with_field_info(optional("contact"), contact.clone())
            .with_field_info(optional("license"), license.clone()),
    );
    let flag = || Value::Disjunction {
        variants: vec![
            DisjunctionVariant {
                is_default: true,
                value: Value::bool(false),
            },
            DisjunctionVariant {
                is_default: false,
                value: Value::Bool(None),
            },
        ],
        default_index: Some(0),
    };
    let config = Value::Struct(
        object()
            .with_field_info(required("version"), Value::string("3.0.0"))
            .with_field_info(optional("info"), info.clone())
            .with_field("selfContained", flag())
            .with_field("expandReferences", flag()),
    );
    DefaultStdlibPackage::new("encoding/openapi")
        .with_const("#Config", config)
        .with_const("#Info", info)
        .with_const("#Contact", contact)
        .with_const("#License", license)
        .with_special("MarshalSchema", 2, 2, |args| {
            // Callers of the registry may only have frozen data. Use the
            // symbolic CUE representation when no source map is available.
            if args[1].kind() != ValueKind::Struct {
                return Err(invalid("expected a schema struct"));
            }
            let text = CueExporter::all()
                .with_cli_layout(true)
                .export_to_string(args[1])
                .map_err(invalid)?;
            marshal(
                args[0],
                [SchemaSource::file(rscue_core::FileId::DUMMY, &text)],
            )
        })
}

fn invalid(error: impl std::fmt::Display) -> ValidatorError {
    ValidatorError::new(
        BottomKind::EvalError,
        format!("error in call to encoding/openapi.MarshalSchema: {error}"),
    )
}

/// Preserve references, bounds and documentation from a schema's struct literals.
pub fn marshal_source<'a>(
    config: &dyn ValueView,
    sources: impl IntoIterator<Item = (Span, &'a str)>,
) -> Result<Value, ValidatorError> {
    marshal(
        config,
        sources
            .into_iter()
            .map(|(span, text)| SchemaSource::scoped(span, text)),
    )
}

fn marshal<'a>(
    config: &dyn ValueView,
    sources: impl IntoIterator<Item = SchemaSource<'a>>,
) -> Result<Value, ValidatorError> {
    if let Some(bottom) = config.bottom_info() {
        return Err(ValidatorError::new(bottom.kind, bottom.message));
    }
    // Project the config once. A bad constraint on any supplied field
    // must be reported even if that field is not used by the generator.
    let text = rscue_export::export_json(config).map_err(invalid)?;
    let mut config: serde_json::Value = serde_json::from_str(&text).map_err(invalid)?;
    let info = config.get_mut("info").map(serde_json::Value::take);
    let version = config
        .get("version")
        .ok_or_else(|| invalid("field not found: version"))?
        .as_str()
        .ok_or_else(|| invalid("version must be a concrete string"))?;
    let expand_references = config
        .get("expandReferences")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let result = generate(
        sources,
        SchemaFormat::OpenApi {
            version,
            info,
            expand_references,
            selector: None,
            all_schemas: true,
        },
    )
    .map_err(invalid)?;
    Ok(Value::string(result.to_string()))
}
