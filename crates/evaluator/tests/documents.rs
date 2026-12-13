//! Encoded documents must be validated against the same live CUE rules as
//! data files. Exercise both the two-argument function and the constraint.
use rscue_evaluator::{CueEvaluator, EvalOptions, EvalOutput};
use rscue_export::export_json;
use serde_json::json;

fn evaluate(source: &str) -> EvalOutput {
    CueEvaluator::new()
        .eval_source(
            source,
            &EvalOptions::default().with_language_version("v0.18.0"),
        )
        .unwrap_or_else(|e| panic!("{source}\n{e}"))
}

fn cases(schema: &str, text: &str, accepts: [bool; 3]) {
    for ((module, function), valid) in [
        ("json", "Validate"),
        ("yaml", "Validate"),
        ("yaml", "ValidatePartial"),
    ]
    .into_iter()
    .zip(accepts)
    {
        let data = json!(text);
        let name = format!("{module}.{function}");
        for direct in [false, true] {
            let expr = if direct {
                format!("{name}({data}, #T)")
            } else {
                format!("{name}(#T)\nvalue: {data}")
            };
            let source = format!("import \"encoding/{module}\"\n#T: {schema}\nvalue: {expr}\n");
            let output = evaluate(&source);
            let result = export_json(&output.value);
            if valid {
                let value: serde_json::Value =
                    serde_json::from_str(&result.unwrap_or_else(|e| panic!("{source}\n{e}")))
                        .unwrap();
                let expected = if direct { json!(true) } else { data.clone() };
                assert_eq!(value, json!({"value":expected}), "{source}");
            } else {
                assert!(result.is_err(), "{source}\n{result:?}");
            }
        }
    }
}

#[test]
fn document_validation_modes_differ_for_omitted_fields() {
    cases("{x: string}", "{}", [true, false, true]);
    cases("{x!: string}", "{}", [false, false, true]);
    cases("{x?: string}", "{}", [true; 3]);
    cases("{x: *1 | int}", "{}", [true; 3]);
    cases("{x: 2}", "{}", [true; 3]);
    cases("{x?: string}", r#"{"x":1}"#, [false; 3]);
    cases("{x?: _|_, ...}", r#"{"x":null}"#, [false; 3]);
}

#[test]
fn document_schemas_keep_patterns_references_and_closed_definitions() {
    cases("{x:int}", r#"{"x":2,"other":1}"#, [false; 3]);
    cases("{x:int,...}", r#"{"x":2,"other":1}"#, [true; 3]);
    cases("{x:int,y:x}", r#"{"x":2,"y":3}"#, [false; 3]);
    cases("{x:int,y:x*2}", r#"{"x":3,"y":6}"#, [true; 3]);
    cases("{x: matchN(1,[int,>=0])}", r#"{"x":2}"#, [false; 3]);
    cases("{x: matchIf(int,>1,string)}", r#"{"x":2}"#, [true; 3]);
    cases(
        r#"{[=~"^key"]: {v: int}}"#,
        r#"{"other":{"v":1}}"#,
        [false; 3],
    );
    cases("{[string]: {v:int}}", r#"{"key":{"v":false}}"#, [false; 3]);
    cases("{[string]: {v:int}}", r#"{"key":{}}"#, [true, false, true]);
    cases(
        "{x: int, children?: [...#T]}",
        r#"{"x":1,"children":[{"x":2}]}"#,
        [true; 3],
    );
    cases(
        "{x: int, children?: [...#T]}",
        r#"{"x":1,"children":[{"x":"a"}]}"#,
        [false; 3],
    );
}

#[test]
fn streams_and_repeated_calls_use_independent_documents() {
    let ok = evaluate(
        r#"
        import "encoding/yaml"
        #T: {x:int,y:x}
        #V: yaml.Validate(#T)
        a: #V & "x: 1\n---\nx: 2"
        b: #V & 'x: 3\ny: 3'
        c: yaml.Validate("x: 4", #T)
        d: yaml.ValidatePartial("", #T)
    "#,
    );
    assert!(!ok.has_errors(), "{:?}", ok.value.collect_errors());
    export_json(&ok.value).unwrap();
    for function in ["Validate", "ValidatePartial"] {
        let result = evaluate(&format!(
            r#"
            import "encoding/yaml"
            v: yaml.{function}("x: 1\n---\nx: true", {{x:int}})
        "#
        ));
        assert!(result.has_errors(), "{function}");
    }
}

#[test]
fn unresolved_schema_guards_and_required_json_fields_remain_partial() {
    for schema in ["{x!:int}", "{x:int,if x>0 {y!:int}}"] {
        let result = evaluate(&format!(
            r#"
            import "encoding/json"
            #T: {schema}
            v: json.Validate(#T) & "{{}}"
        "#
        ));
        assert!(
            !result.has_errors(),
            "{schema}: {:?}",
            result.value.collect_errors()
        );
        assert!(export_json(&result.value).is_err(), "{schema}");
    }
}

#[test]
fn document_validation_reports_each_conflicting_field() {
    for (module, function) in [
        ("yaml", "Validate"),
        ("yaml", "ValidatePartial"),
        ("json", "Validate"),
    ] {
        let result = evaluate(&format!(
            r##"
            import "encoding/{module}"
            v: {module}.{function}(#"{{"a": "bad1", "b": "bad2"}}"#, {{a:int,b:int}})
        "##
        ));
        let errors = result.value.collect_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        let causes = &errors[0].group.expect("expected both errors").causes;
        assert_eq!(causes.len(), 2, "{errors:?}");
        for (cause, bad) in causes.iter().zip(["bad1", "bad2"]) {
            assert!(cause.message.contains(bad), "{cause:?}");
            assert!(cause.message.contains(function), "{cause:?}");
        }
    }
}

#[test]
fn only_concrete_validation_requires_nested_validators_to_be_finished() {
    for (module, func, valid) in [
        ("yaml", "Validate", false),
        ("yaml", "ValidatePartial", true),
        ("json", "Validate", true),
    ] {
        let extra = if module == "yaml" {
            "import \"encoding/yaml\""
        } else {
            ""
        };
        let output = evaluate(&format!(
            r##"
            import "encoding/json"
            {extra}
            #T: {{d:json.Validate({{a!:int}})}}
            v: {module}.{func}(#T)
            v: #"{{"d":"{{}}"}}"#
        "##
        ));
        assert_eq!(!output.has_errors(), valid, "{module}.{func}");
        assert_eq!(export_json(&output.value).is_ok(), valid, "{module}.{func}");
    }
}

#[test]
fn invalid_documents_are_errors_even_against_top() {
    for src in [
        r#"json.Validate("invalid", _)"#,
        r#"json.Validate(_) & "{""#,
        "json.Validate(1, _)",
    ] {
        let output = evaluate(&format!("import \"encoding/json\"\nv: {src}\n"));
        assert!(output.has_errors(), "{src}");
    }
}
