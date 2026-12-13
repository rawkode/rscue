//! Small differential examples for the CUE v0.18 predeclared values and operators.
use rscue_evaluator::{CueEvaluator, EvalOptions, EvalOutput};
use rscue_export::export_json;
use serde_json::{Value, json};

fn evaluate(source: &str) -> EvalOutput {
    CueEvaluator::new()
        .eval_source(
            source,
            &EvalOptions::default().with_language_version("v0.18.0"),
        )
        .unwrap()
}

fn export(source: &str) -> Value {
    let result = evaluate(source);
    assert!(!result.has_errors(), "{:?}", result.value.collect_errors());
    serde_json::from_str(&export_json(&result.value).unwrap()).unwrap()
}

#[test]
fn slices_on_bytes_preserve_raw_octets() {
    assert_eq!(
        export(r#"x: 'abc'[1:3], y: 'x\xffy'[1:2], z: [1,2,3][1:]"#),
        json!({"x":"YmM=","y":"/w==","z":[2,3]})
    );
    for value in [
        "'abc'[0:4]",
        "'abc'[2:1]",
        "'abc'[-1:]",
        "string[1:2]",
        "[1][1.0:]",
    ] {
        assert!(evaluate(&format!("v: {value}")).has_errors(), "{value}");
    }
}

#[test]
fn an_incomplete_slice_can_resolve_after_unification() {
    for value in ["{}.missing[0:1]", "([1] | [2])[:1]", "[1, 2][int:2]"] {
        let result = evaluate(&format!("v: {value}"));
        assert!(
            !result.has_errors(),
            "{value}: {:?}",
            result.value.collect_errors()
        );
        assert!(export_json(&result.value).is_err());
    }
    assert_eq!(
        export("#S: {n: int, x: [1, 2][:n]}\nv: #S & {n: 1}"),
        json!({"v":{"n":1,"x":[1]}})
    );
}

#[test]
fn float_range_types_are_bounded_numbers() {
    assert_eq!(
        export("a: float32 & 1, b: int & float64 & 2, c: 2.5 & float32"),
        json!({"a":1,"b":2,"c":2.5})
    );
    for value in ["float & 1", "float32 & 1e39", "float64 & -1e309"] {
        assert!(evaluate(&format!("v: {value}")).has_errors(), "{value}");
    }
}

#[test]
fn list_operations_preserve_validators_when_copying_elements() {
    let schema = "import \"list\"\nimport \"strings\"\nx: list.Repeat([uint8], 2)\ny: list.Reverse([strings.MaxRunes(3)])";
    assert_eq!(
        export(&format!("{schema}\nx: [0, 255]\ny: [\"abc\"]")),
        json!({"x":[0,255], "y":["abc"]})
    );
    for invalid in ["x: [256, 1]", "x: [0, -1]", "x: [0, 1.5]", "y: [\"abcd\"]"] {
        let result = evaluate(&format!("{schema}\n{invalid}"));
        assert!(result.has_errors(), "{invalid} should be rejected");
    }
}
