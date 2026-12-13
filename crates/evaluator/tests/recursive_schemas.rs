//! Recursive CUE schemas must stop expanding when they revisit a pending
//! constraint. These examples exercise the cases behind upstream CUE issues
//! 3364, 4006, 4377 and 4475.
use rscue_core::BottomKind;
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
fn strict_cyclic_embeddings_share_a_closed_boundary() {
    let schema = r#"
        #A: {#B, a: string}
        #B: {#C}
        #C: {#A}
        #D: #A & {}
        out: #D & #B & {a: "hello"}
    "#;
    assert_eq!(export(schema), json!({"out":{"a":"hello"}}));
    let result = evaluate(&format!("{schema}\nout: extra: 1\n"));
    assert!(
        result
            .value
            .collect_errors()
            .iter()
            .any(|e| e.kind == BottomKind::NotAllowedField)
    );
}

#[test]
fn structural_cycle_through_a_let_binding_is_reported() {
    let result = evaluate(
        r#"
        out: _src.out
        _src: {
            repeat: {let L = self, L.a}
            data: {let M = self, a: a: M}
            out: repeat & data
        }
    "#,
    );
    assert!(
        result
            .value
            .collect_errors()
            .iter()
            .any(|e| e.kind == BottomKind::StructuralCycle)
    );
}

#[test]
fn recursive_alternatives_are_selected_before_recursing() {
    let result = export(
        r#"
        out: [for t in ["bool", ["list", "string"], ["b", ["list", "bool"]]] {
            (#T & {#type: t}).out
        }]
        #T: {
            let F = self
            {#type!: "string" | "bool", out: {}} |
            {#type!: ["list", _], out: items: (#T & {#type: F.#type[1]}).out} |
            {#type!: ["a", _], out: items: (#T & {#type: F.#type[1]}).out} |
            {#type!: ["b", _], out: items: (#T & {#type: F.#type[1]}).out} |
            {#type!: ["c", _], out: items: (#T & {#type: F.#type[1]}).out}
        }
    "#,
    );
    assert_eq!(
        result,
        json!({"out":[{}, {"items":{}}, {"items":{"items":{}}}]})
    );
}

#[test]
fn wrapping_a_recursive_definition_does_not_change_the_selected_value() {
    let branches = r#"{t!: "leaf", out: {}} |
        {t!: "r1", out: next: (#T & {t: "leaf"}).out} |
        {t!: "r2", out: next: (#T & {t: "leaf"}).out} |
        {t!: "r3", out: next: (#T & {t: "leaf"}).out}"#;
    for expr in [
        branches.to_string(),
        format!("{{{branches}}}"),
        format!("{{x:1}} & ({branches})"),
    ] {
        let schema = format!("#T: {expr}");
        let select = r#"out: (#T & {t: "r1"}).out"#;
        for source in [format!("{select}\n{schema}"), format!("{schema}\n{select}")] {
            assert_eq!(export(&source), json!({"out":{"next":{}}}), "{source}");
        }
    }
}

#[test]
fn embedding_a_pending_struct_in_its_own_let_reads_existing_fields() {
    for source in [
        "p: {let P = {p}, x: _, P.x}",
        "p~(S): {let P = {S}, x: _, P.x}",
    ] {
        let output = evaluate(source);
        assert!(!output.has_errors(), "{:?}", output.value.collect_errors());
        assert!(export_json(&output.value).is_err());
        assert_eq!(
            export(&format!("{source}\np: x: {{y: 5}}")),
            json!({"p":{"x":{"y":5},"y":5}})
        );
    }
}

#[test]
fn a_temporary_argument_may_reference_an_enclosing_struct() {
    let actual = export(
        r#"
        #Transform: {
            _input: {...}
            regions: [if _input.app != _|_ {_input.app.region}]
        }
        x: {
            let X = self
            regions: (#Transform & {_input: X}).regions
            app: region: or(["west", "east"]) & "west"
        }
    "#,
    );
    assert_eq!(
        actual,
        json!({"x":{"regions":["west"],"app":{"region":"west"}}})
    );
}

#[test]
fn recursive_alternatives_can_embed_their_shared_constraints() {
    for choice in ["#A | #B", "or([#A, #B])"] {
        let source = format!(
            r#"
            #X: {{type!: string, ...}}
            #X: {choice}
            #A: {{#X, type!: "a", x?: int}}
            #B: {{#X, type!: "b", y!: int}}
        "#
        );
        assert_eq!(export(&source), json!({}));
    }
}

#[test]
fn scalar_embeddings_are_visible_to_dependent_expressions_in_either_order() {
    let actual = export(
        r#"
        a: {let R = self, "abc", [R + ""][0]}
        b: {let R = self, [R + ""][0], "abc"}
        c: {let R = self, "abc", #extra: R + "d"}.#extra
        d: ({42, #foo: 1} & {_, opt?: string, #bar: true})
    "#,
    );
    assert_eq!(actual, json!({"a":"abc","b":"abc","c":"abcd","d":42}));
}

#[test]
fn embeddings_distinguish_optional_constraints_from_a_struct_value() {
    for expr in ["{_, x: 1}", "{!=null, x: 1}", "{!={x: 2}, x: 1}"] {
        assert_eq!(export(&format!("v: {expr}")), json!({"v":{"x":1}}));
    }
    assert_eq!(export("v: {1, x?: string}"), json!({"v":1}));
    assert_eq!(export("v: {_, #def: int} & {}"), json!({"v":{}}));
    for expr in [
        "{1, x!: int}",
        "{1} & {}",
        "{1, #a: 2} & {#b: 3}",
        "{!=1, x: 1}",
        "{!={x: 1}, x: 1}",
    ] {
        let result = evaluate(&format!("v: {expr}"));
        assert!(result.has_errors(), "{expr}");
    }
}

#[test]
fn a_selector_reading_an_active_sibling_does_not_discard_a_default() {
    for helper in ["_helper", "helper"] {
        let data = format!("{helper}: extra: out.one + 1");
        let value =
            format!("out: {{*{helper} | {{}}, one: 1, enable: *true | false, if enable {{}}}}");
        for source in [format!("{data}\n{value}"), format!("{value}\n{data}")] {
            let value = export(&source);
            assert_eq!(value["out"]["extra"], 2, "{source}");
        }
    }
}

#[test]
fn list_comprehensions_can_select_earlier_elements() {
    let input = r#"
        rows: [
            {value: 0},
            for i in [0, 1, 2] {
                let previous = rows[i]
                value: previous.value + 1
                if previous.value > 0 {prior: previous}
            },
        ]
    "#;
    assert_eq!(
        export(input)["rows"][3],
        json!({"value": 3, "prior": {"value": 2, "prior": {"value":1}}})
    );
    let input = r#"
        states: [
            {st: "A"},
            for i in [0, 1] {
                let prev = states[i]
                if prev.st == "B" {prev}
                st: "B"
            }
        ]
    "#;
    assert_eq!(
        export(input)["states"],
        json!([{"st":"A"},{"st":"B"},{"st":"B"}])
    );
}

#[test]
fn mutual_bounds_can_read_a_fixed_scalar_without_retaining_a_cycle() {
    for fields in [
        "a: 0 | 1, a: !=b, b: 0 | 1, b: !=a, a: 0",
        "b: 0 | 1, b: !=a, a: 0 | 1, a: !=b, a: 0",
        "a: (0 | 1) & !=b & 0, b: (0 | 1) & !=a",
        "a: 0 | 1, a: !=b, b: 0 | 1, b: !=a, b: 1",
    ] {
        assert_eq!(export(fields), json!({"a":0, "b":1}), "{fields}");
        assert!(evaluate(&format!("{fields}, a:b")).has_errors());
    }
    assert_eq!(export("a:a|1,a:0"), json!({"a": 0}));
    assert!(export_json(&evaluate("a:a|1,a:int").value).is_err());
    assert!(evaluate("a:a+1,a:0").has_errors());
}

#[test]
fn repeated_arithmetic_cycles_retry_all_intermediate_values() {
    let direct = r#"
        total: {a: x, b: a + 2, c: b - 2, x: c, x: 5.0}
        total: {a: x, b: a + 2, c: b - 2, x: c, x: 5.0}
    "#;
    let sources = r#"
        items: {
            first:  {a: x, b: a * 2, y: b, c: y, d: c / 2, x: d, x: 5.0}
            second: {c: y, d: c / 2, x: d, x: 5.0, a: x, b: a * 2, y: b}
        }
        total: {for _, v in items {v}}
    "#;
    for (src, value) in [(direct, 7.0), (sources, 10.0)] {
        let total = &export(src)["total"];
        assert_eq!(total["x"].as_f64(), Some(5.0));
        assert_eq!(total["b"].as_f64(), Some(value));
        assert!(evaluate(&format!("{src}\ntotal: a: 6.0")).has_errors());
    }
}

#[test]
fn deep_list_expressions_finish_on_the_evaluator_worker() {
    use std::fmt::Write;

    // Resolve an acyclic chain from the head. Each link nests a selector,
    // list iteration and arithmetic, giving debug builds large native frames.
    let mut source = String::from("out: _step0\n");
    for i in 0..300 {
        writeln!(source, "_step{i}: [for x in [_step{}] {{x + 1}}][0]", i + 1).unwrap();
    }
    source.push_str("_step300: 0\n");
    assert_eq!(export(&source), json!({"out":300}));
}

#[test]
fn recreating_a_validator_does_not_hide_a_recursive_subject() {
    for validator in ["matchN(1, [_schema])", "matchIf(_, _schema, _)"] {
        let result = evaluate(&format!("_schema: {{#x: {validator}, #x: {{}}}}\n_schema"));
        let errors = result.value.collect_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("does not satisfy match")),
            "{errors:?}"
        );
    }
}

#[test]
fn validators_check_every_distinct_recursive_child() {
    for schema in [
        "matchN(1, [{next?: #Node, value?: int}])",
        "matchIf(_, {next?: #Node, value?: int}, _)",
    ] {
        let source = format!("#Node: {schema}\nout: #Node & {{ next: next: next: value: 7 }}");
        assert_eq!(
            export(&source),
            json!({"out":{"next":{"next":{"next":{"value":7}}}}})
        );
        let invalid = source.replace("value: 7", "value: false");
        assert!(evaluate(&invalid).has_errors(), "{invalid}");
    }
}
