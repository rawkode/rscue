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

#[test]
fn structural_reentry_stops_even_when_each_call_builds_a_new_receiver() {
    for source in [
        "f: {x: _, let X = x, out: (X & {x: X}).out}\nout: (f & {x: f}).out",
        "f: {n: _, let N = n, out: {r: (f & {n: N}).out.r}}\nout: (f & {n: 1}).out",
        "f: n: (f & {n: {}}).n\nf: n: {}\n[string]: {n: {}}\nf: [string]: {}",
        "x: {y: x & {for k, v in y.y {(k): v}}}",
        "a: [string]: b: a\na: c: b: c: b: c: {}",
    ] {
        let result = evaluate(source);
        let errors = result.value.collect_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.kind == BottomKind::StructuralCycle),
            "{source} {errors:?}"
        );
    }

    // A scalar dependency can still receive a concrete value later.
    let result =
        evaluate("g: {x: _, let X = x, out: {r: (X & {x:X}).out.r + 1}}\ny: (g & {x:g}).out");
    assert!(!result.has_errors(), "{:?}", result.value.collect_errors());
}

#[test]
fn inline_calls_can_recur_on_changing_bindings() {
    let source = r#"
        _count: {
            n: int
            let N = n
            out: [if N > 0 {(_count & {n: N-1}).out + 1}, if N == 0 {0}][0]
        }
        _inc: {n: int, out: n+1}
        count: (_count & {n: 12}).out
        nested: (_inc & {n: (_inc & {n: 3}).out}).out
    "#;
    assert_eq!(export(source), json!({"count":12,"nested":5}));
    let copy = r#"
        #Copy: {
            param: {...}
            result: {for k, v in param {(k): (#Copy & {param: v}).result}}
        } | {
            param: [...]
            result: [for v in param {(#Copy & {param: v}).result}]
        } | {
            param: number
            result: param
        }
        _foo: #Copy
        _foo: param: a: [{b: [{c: [{d: 134}]}]}]
        out: _foo.result
    "#;
    assert_eq!(
        export(copy),
        json!({"out":{"a":[{"b":[{"c":[{"d":134}]}]}]}})
    );
}

#[test]
fn inline_projections_can_inspect_an_ancestor_without_forcing_their_own_result() {
    let source = r#"
        #Lookup: {
            input: {...}
            output: [for _, v in input if v.show != _|_ {v}]
        }
        root: {
            self: show: true
            others: (#Lookup & {input: root}).output
        }
        scalar: {p: {x: p, y: 1}}.p.x.y
    "#;
    assert_eq!(
        export(source),
        json!({"root":{"self":{"show":true},"others":[{"show":true}]},"scalar":1})
    );
}

#[test]
fn inline_selection_follows_separate_bindings_across_comprehension_iterations() {
    let source = r#"
        #Exporter: {
            #conf~(CONF): {...}
            _imports: [...]
            _values: [...]
            out: [
                for v in _values {v},
                for item in _imports for v in ({#conf: CONF} & item.#export).out {v},
            ]
        }
        _leaf: #export: #Exporter & {_values: [1, 2]}
        _branch: #export: #Exporter & {_imports: [_leaf], _values: [0]}
        out: (#Exporter & {_imports: [_branch]}).out
    "#;
    assert_eq!(export(source), json!({"out":[0,1,2]}));
}

#[test]
fn cyclic_alternatives_keep_every_consistent_solution() {
    let cycle = "a: b & {x:1} | {y:1}\nb: {x:2} | c & {z:2}\nc: a & {y:3} | {z:3}";
    for source in [
        cycle,
        "a: a & 1 | 2",
        "a: b & 1 | 2, b: c & 1 | 3, c: a & 1 | 4",
    ] {
        let result = evaluate(source);
        assert!(!result.has_errors(), "{source}");
        assert!(export_json(&result.value).is_err(), "{source}");
    }

    // Refining an earlier field also needs to recheck both later readers.
    assert_eq!(
        export(&format!("{cycle}\na: y: 1")),
        json!({"a":{"y":1}, "b":{"x":2}, "c":{"z":3}})
    );
    for order in [
        "a: b & 1 | 2, b: c, c: a & 1 | 4",
        "c: a & 1 | 4, b: c, a: b & 1 | 2",
    ] {
        assert_eq!(
            export(&format!("{order}, a: 2")),
            json!({"a":2, "b":4, "c":4})
        );
    }
}

#[test]
fn concrete_json_breaks_the_cycle_between_marshal_and_unmarshal() {
    // The intended result of cue/testdata/cycle/issue2627.txtar (toJSON).
    let src = r#"import "encoding/json"
        x: a: 5
        y: json.Marshal(x)
        x: json.Unmarshal(y)
    "#;
    assert_eq!(export(src), json!({"x":{"a":5}, "y":r#"{"a":5}"#}));
}

#[test]
fn a_dynamic_field_can_supply_the_next_dynamic_label() {
    // The intended result of cue/testdata/definitions/dynamic.txtar (chained).
    let src = r#"x: {(a.b): "foo", (x.hello): "true", a: b: "hello"}"#;
    assert_eq!(
        export(src),
        json!({"x":{"a":{"b":"hello"},"hello":"foo","foo":"true"}})
    );
}

#[test]
fn validating_a_definition_cannot_assume_its_own_result() {
    for name in ["#S", "_s", "s"] {
        for rule in [
            "matchN(1, [{n: SELF}])",
            "matchN(0, [{n: SELF}])",
            "matchN(1, [{}, {n: SELF}])",
            "matchIf(_, {n: SELF}, _)",
        ] {
            let rule = rule.replace("SELF", name);
            for subject in ["{n: {}}", "{n: n: n: _}"] {
                let source = format!("{name}: {rule} & {subject}");
                assert!(evaluate(&source).has_errors(), "{source}");
            }
        }
        // This branch is independently impossible, since the child cannot
        // be both an integer and a struct. No recursive assumption is needed.
        let negative = format!("{name}: matchN(0, [{{n: {name}}}]) & {{n: 1}}");
        assert!(!evaluate(&negative).has_errors(), "{negative}");
    }
}

#[test]
fn schema_probes_check_data_without_overwriting_the_subject() {
    for source in [
        "#S: matchN(0, [{}]) & {n!: int}",
        "#S: matchN(0, [{x: 1}]) & {x?: string}",
        "#S: matchN(0, [{x: 1}]) & {[string]: string}",
        "#S: matchN(1, [{x: 2}]) & {x: *1 | 2}",
        "#S: matchN(1, [[{extra: 1}]]) & [close({})]",
        "#S: matchIf({x: 2}, _, int) & {x: *1 | 2}",
    ] {
        assert!(evaluate(source).has_errors(), "{source}");
    }

    let source = r#"
        a: matchN(1, [{extra: int}]) & close({})
        b: matchN(1, [{child: {extra: 1}}]) & {child: close({})}
        c: matchIf({x: 1}, {}, int) & {x?: string}
        d: matchN(1, [{x: 2}, {x: 1}]) & {x: *1 | 2}
        e: matchN(1, [[{x: 2}]]) & [{x: *1 | 2}]
    "#;
    assert_eq!(
        export(source),
        json!({"a":{}, "b":{"child":{}}, "c":{}, "d":{"x":1}, "e":[{"x":1}]})
    );

    // The probe can ignore closedness without opening the resulting value.
    let extended = format!("{source}\na: extra: 1");
    assert!(evaluate(&extended).has_errors());
}

#[test]
fn reverse_sibling_chains_are_evaluated_before_freezing_in_source_order() {
    use rscue_core::ValueView;
    use std::fmt::Write;

    // #4540. Resolving this from the first item by recursing into every
    // dependency used to exceed the structural recursion guard by d=400.
    // The value is a shared DAG. Walking one path avoids a quadratic export.
    const DEPTH: usize = 2000;
    let mut source = String::from(
        r#"
        #Task: {cmd: string, deps?: [...#Node]}
        #Group: {type: "group"}
        #Node: #Task | #Group
        tasks: [string]: (#Task | #Group)
        tasks: {
        "#,
    );
    for i in (1..=DEPTH).rev() {
        writeln!(source, "n{i}: {{cmd: \"{i}\", deps: [n{}]}}", i - 1).unwrap();
    }
    source.push_str("n0: {cmd: \"0\"}\n}\n");
    let result = evaluate(&source);
    assert!(!result.has_errors(), "{:?}", result.diagnostics);
    let tasks = result.value.lookup_field("tasks").unwrap();
    assert_eq!(tasks.struct_len(), DEPTH + 1);
    let (first, mut node) = tasks.struct_field(0).unwrap();
    assert_eq!(first.label, format!("n{DEPTH}"));
    for i in (0..=DEPTH).rev() {
        assert_eq!(
            node.lookup_field("cmd").unwrap().as_str().unwrap(),
            i.to_string()
        );
        if i > 0 {
            node = node.lookup_field("deps").unwrap().list_elem(0).unwrap();
        }
    }
    assert_eq!(tasks.struct_field(DEPTH).unwrap().0.label, "n0");

    // A direct selection skips whole-package materialization. Resolve the
    // same long chain without forcing a separate failing task.
    source.push_str("tasks: ignored: {bad: true}\n");
    let selection = CueEvaluator::new()
        .eval_source(
            &source,
            &EvalOptions::default()
                .with_language_version("v0.18.0")
                .with_expr(format!("tasks.n{DEPTH}.deps[0].cmd")),
        )
        .unwrap();
    assert!(!selection.has_errors(), "{:?}", selection.diagnostics);
    assert_eq!(selection.value.as_str().unwrap(), (DEPTH - 1).to_string());
}

#[test]
fn planning_sibling_reads_preserves_invalid_branches_and_optional_fields() {
    let source = r#"
        #Task: {cmd: string, deps?: [...#Node]}
        #Group: {type: "group"}
        #Node: #Task | #Group
        tasks: [string]: #Node
        tasks: {
            child: {cmd: "build", deps: [parent, parent]}
            a: {cmd:"a"}, b: {cmd:"b"}, c: {cmd:"c"}, d: {cmd:"d"}
            e: {cmd:"e"}, f: {cmd:"f"}, g: {cmd:"g"}, h: {cmd:"h"}
            missing?: _|_
            parent: {type: "group"}
        }
    "#;
    let data = export(source);
    assert!(data["tasks"].get("missing").is_none());
    assert_eq!(data["tasks"]["child"]["deps"][1], json!({"type":"group"}));
    let invalid = source.replace("parent: {type:", "parent: {extra: true, type:");
    assert!(evaluate(&invalid).has_errors());
}

#[test]
fn sibling_order_uses_lexical_scope_for_explicit_schemas_and_scalar_expressions() {
    use rscue_core::ValueView;
    use std::fmt::Write;

    let mut source =
        String::from("#Node: {cmd: string, deps?: [...#Node]} | {type: \"group\"}\ntasks: {\n");
    for i in (1..=420).rev() {
        writeln!(source, "n{i}: #Node & {{cmd: \"x\", deps: [n{}]}}", i - 1).unwrap();
    }
    source.push_str("n0: {cmd: \"x\"}\n}\n");
    let out = evaluate(&source);
    assert!(!out.has_errors(), "{:?}", out.diagnostics);
    assert_eq!(out.value.lookup_field("tasks").unwrap().struct_len(), 421);

    // Local n1 shadows the sibling with the same spelling. The earlier
    // field must still see it when visiting the outer fields in dependency order.
    let mut source = String::from("local: {n1: 9, use: n1}\n");
    for i in (1..=2000).rev() {
        writeln!(source, "n{i}: n{} + 1", i - 1).unwrap();
    }
    source.push_str("n0: 0\n");
    let data = export(&source);
    assert_eq!(data["n2000"], json!(2000));
    assert_eq!(data["local"]["use"], json!(9));

    source.push_str("bad: 1 & 2\nselected: n2000 + n1999\n");
    let selected = CueEvaluator::new()
        .eval_source(&source, &EvalOptions::default().with_expr("selected"))
        .unwrap();
    assert!(!selected.has_errors(), "{:?}", selected.diagnostics);
    assert_eq!(export_json(&selected.value).unwrap().trim(), "3999");
}

#[test]
fn long_list_conjunctions_keep_each_element_and_check_late_conflicts() {
    // A shared list tail and thousands of refinements contribute to the same
    // two elements. Resolving those declarations must not recurse per list.
    let mut source = String::from("out: [...(int & >=0)]");
    source.push_str(&" & [1, 2]".repeat(1600));
    assert_eq!(export(&source), json!({"out": [1, 2]}));
    source.push_str(" & [1, 3]");
    assert!(evaluate(&source).has_errors());
}

#[test]
fn go_018_export_compatibility_is_sensitive_to_key_order_and_json_inputs() {
    let options = EvalOptions {
        go_cue_018_compat: true,
        ..EvalOptions::default().with_language_version("v0.18.0")
    };
    let evaluate = |src| CueEvaluator::new().eval_source(src, &options).unwrap();
    let source = r##"import j "encoding/json"
        forward: x: {(a): "name", (x.key): 1, a: "key"}
        reverse: x: {(x.key): 1, (a): "name", a: "key"}
        scalar: {obj: 5, s: j.Marshal(obj), obj: j.Unmarshal(s)}
        fixed: {obj: a: 5, s: j.Marshal(obj), obj: j.Unmarshal(s), s: #"{"a":5}"#}
        independent: {obj: a: 5, s: j.Marshal(obj), other: j.Unmarshal(s)}
    "##;
    let result = evaluate(source);
    let value: Value = serde_json::from_str(&export_json(&result.value).unwrap()).unwrap();
    assert_eq!(value["forward"]["x"], json!({"a":"key", "key":"name"}));
    assert_eq!(value["reverse"]["x"]["name"], 1);
    assert_eq!(value["scalar"]["s"], "5");
    assert_eq!(value["fixed"]["obj"]["a"], 5);
    assert_eq!(value["independent"]["other"]["a"], 5);
    let cycle = evaluate(
        r#"import j "encoding/json"
        obj: a: 5
        s: j.Marshal(obj)
        obj: j.Unmarshal(s)
    "#,
    );
    assert!(export_json(&cycle.value).is_err());
}
