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

#[test]
fn separate_closed_definitions_intersect_pattern_domains() {
    let defs = r#"#A: {[=~"^[a-s]*$"]: int}
#B: {[=~"^[m-z]*$"]: int}"#;
    for conjunction in ["#A & #B", "{#A, #B}", "#A\n#C: #B"] {
        let source = format!("{defs}\n#C: {conjunction}");
        for label in ["aaa", "zzz", "moo"] {
            let value = format!("{{{label}:1}}");
            for fields in [format!("c: #C & {value}"), format!("c: #C\nc: {value}")] {
                let input = format!("{source}\n{fields}");
                if label == "moo" {
                    assert_eq!(export(&input), json!({"c":{"moo":1}}));
                } else {
                    assert!(evaluate(&input).has_errors(), "{input}");
                }
            }
        }
    }
    assert_eq!(
        export(
            r#"#S: {[=~"^a"]: int}
#S: {[=~"^z"]: int}
s: #S
s: {abc:1, zzz:2}"#
        ),
        json!({"s":{"abc":1,"zzz":2}})
    );
}

#[test]
fn invalid_pattern_labels_surface_even_without_matching_fields() {
    for pattern in [r#"=~"BAD)""#, "1 & 2", "_|_"] {
        for fields in ["", ", x: 2"] {
            let source = format!("s: {{[{pattern}]: string{fields}}}");
            assert!(evaluate(&source).has_errors(), "{source}");
        }
    }
    assert!(evaluate("s: {[~(K, _)]: _, x: 1}").has_errors());
    assert!(evaluate("s: {[for x in [1,2] {x}]: int}").has_errors());
}

#[test]
fn pattern_labels_can_depend_on_the_final_field_set() {
    let input = r#"
cue: {[or(tags.modules)]: y: {}}
tags: [_]: [...or([for command, _ in cue {command}])]
tags: modules: ["login", "mod"]
cue: close({login: _, mod: _, other: {}})
"#;
    assert_eq!(
        export(input),
        json!({"cue":{"login":{"y":{}}, "mod":{"y":{}}, "other":{}}, "tags":{"modules":["login", "mod"]}})
    );
}

#[test]
fn arithmetic_checks_decimal_range_before_the_next_operation() {
    for op in [
        "1e100000 * 10",
        "1e100000 + 9e100000",
        "-1e100000 * 10.0",
        "1e-100000 * 0.1",
        "1e-100000 / 10",
        "1e100000 / 0.1",
        "(1e100000 * 10) * 0",
    ] {
        let out = evaluate(&format!("x: {op}"));
        assert!(out.has_errors(), "{op}");
    }
    for op in [
        "1e99999 * 10",
        "1e100000 * 1.0",
        "1e-99999 * 0.1",
        "0.0 * 1e100000",
    ] {
        assert!(!evaluate(&format!("x: {op}")).has_errors(), "{op}");
    }
    // A 100-digit integer remains exact until the tenth squaring.
    let mut src = format!("_n0: 1{}\n", "0".repeat(99));
    for i in 0..9 {
        src.push_str(&format!("_n{}: _n{i} * _n{i}\n", i + 1));
    }
    assert!(!evaluate(&format!("{src}x: _n9 * 10")).has_errors());
    assert!(evaluate(&format!("{src}x: _n9 * _n9")).has_errors());
}

#[test]
fn recursive_pattern_slices_read_the_current_field_length() {
    let source = r#"
_Q: [{pos: 0}, {pos: 1}]
#d: {[string]~(rn,_): [...{pos: uint}] & _Q[:len(#d[rn])]}
#d: {ben: [{}], empty: [], both: [{}, {}]}
d: #d
"#;
    assert_eq!(
        export(source),
        json!({"d":{"ben":[{"pos":0}],"empty":[],"both":[{"pos":0},{"pos":1}]}})
    );
}

#[test]
fn invalid_index_types_differ_from_unresolved_selections() {
    for index in ["_", "bool", "float", "bytes", "null", "1.0"] {
        for subject in ["[1]", "{}"] {
            let src = format!("x: {subject}[{index}]");
            assert!(evaluate(&src).has_errors(), "{src}");
        }
    }
    for expr in ["[1][int]", "{}[string]", "[1][0|1]", "_[null]"] {
        let result = evaluate(&format!("x: {expr}"));
        assert!(!result.has_errors(), "{expr}");
        assert!(export_json(&result.value).is_err());
    }
}

#[test]
fn builtin_package_names_are_checked_before_field_lookup() {
    let bad = evaluate("import \"x/y\"\nx: [y]");
    assert!(bad.has_errors());
    let unresolved = evaluate("import \"list\"\nx: list.max");
    assert!(!unresolved.has_errors());
    assert!(export_json(&unresolved.value).is_err());
    assert_eq!(export("x: 2 & __no_sharing"), json!({"x":2}));
}

#[test]
fn a_default_set_can_be_narrowed_without_reselecting_unmarked_values() {
    assert_eq!(
        export(
            r#"
        nested: *(1 | *2) | 3
        selected: (*1 | *(*2 | 3)) & (2 | 3)
        common: (*1 | *2 | 3) & (1 | *2 | *3)
        byBound: (*1 | *2 | 3) & >=2
        byStruct: (*{x: 1} | *{x: 2} | {x: 3}) & {x: >=2}
        "#
        ),
        json!({"nested":2,"selected":2,"common":2,"byBound":2,"byStruct":{"x":2}})
    );
    for value in [
        "(*1 | *2 | 3) & (1 | 2 | *3)",
        "*(1 | 2) | 3",
        "*1 | *2 | 3",
    ] {
        let result = evaluate(&format!("v: {value}"));
        assert!(!result.has_errors(), "{value}");
        assert!(export_json(&result.value).is_err(), "{value}");
    }
}

#[test]
fn close_applies_per_alternative_and_respects_explicit_tails() {
    assert_eq!(
        export(
            r#"
        let opts = close({a?: int} | *{b?: int})
        a: opts & {a: 1}
        b: opts & {b: 2}
        required: close({a!: int} | {b!: int}) & {b: 1}
        ellipsis: close({a: 1, ...} | {b: 1}) & {c: 2}
        scalar: close(*{} | 0) & 0
        any: close(_) & {a: 1}
        list: close([1, ...int]) & [1, 2]
    "#
        ),
        json!({
            "a":{"a":1}, "b":{"b":2}, "required":{"b":1}, "ellipsis":{"a":1,"c":2},
            "scalar":0, "any":{"a":1}, "list":[1,2]
        })
    );
    for expr in [
        "close(*{} | 0) & {a: 1}",
        "close({a?: int} | *{b?: int}) & {c: 1}",
        "close([1, ...int]) & [1, \"bad\"]",
    ] {
        assert!(evaluate(&format!("x: {expr}")).has_errors(), "{expr}");
    }
}

#[test]
fn a_deferred_computation_can_disambiguate_a_read_and_still_accept_input() {
    assert_eq!(
        export(
            r#"
        choice: {a: string, b: "\(a)"} | {a: null, b: ""}
        selected: choice.b
        supplied: choice & {a: "x"}
        let fn = { in: value: string, out: "-\(in.value)-" } | {in: value: null, out: ""}
        let outer = {inner: string | *null}
        empty: (fn & {in: value: outer.inner}).out
        nonempty: (fn & {in: value: "y"}).out
        "#
        ),
        json!({"choice":{"a":null,"b":""}, "selected":"", "supplied":{"a":"x","b":"x"}, "empty":"", "nonempty":"-y-"})
    );
    let alternatives = evaluate("x: {a: string, b: a} | {a: null, b: 2}");
    assert!(!alternatives.has_errors());
    assert!(export_json(&alternatives.value).is_err());
}

#[test]
fn fixed_unary_operands_fail_only_when_evaluated() {
    for value in ["-int", "!bool", "!=string", "int[1]", "string.foo"] {
        assert!(evaluate(&format!("x: {value}")).has_errors(), "{value}");
        assert!(
            !evaluate(&format!("if false {{x: {value}}}")).has_errors(),
            "{value}"
        );
    }
    assert_eq!(
        export("#S:{n:int, x:-n}\ny:#S & {n:1}"),
        json!({"y":{"n":1,"x":-1}})
    );
}

#[test]
fn embedded_computations_and_choices_keep_their_value_kind() {
    let result = evaluate(
        r#"
        _t: {#p: string, "hello \(#p)"}
        r: "\(_t)"
        a: *1 | int
        b: *3 | int
        choices: {b & a}
    "#,
    );
    assert!(!result.has_errors(), "{:?}", result.value.collect_errors());
    assert!(export_json(&result.value).is_err());
    assert_eq!(
        export(
            r#"
        x: {*1 | 2} & 2
        y: {*int | string} & "value"
        z: {#n: 2, *#n | 3}
        item: {*{a: 1} | 2} & 2
    "#
        ),
        json!({"x":2,"y":"value","z":2,"item":2})
    );
}

#[test]
fn applying_a_type_to_an_embedded_alternative_does_not_replay_its_parent() {
    let incomplete = evaluate("v: {*int|string} & int");
    assert!(!incomplete.has_errors());
    assert!(export_json(&incomplete.value).is_err());
    assert_eq!(
        export("v: {*[1]|[2]} & [1], w: {*1|2} & >0"),
        json!({"v":[1], "w":1}),
    );
    for expr in ["{*int|string} & [1]", "{*{a:1}|[]} & string"] {
        assert!(evaluate(&format!("v: {expr}")).has_errors(), "{expr}");
    }
}

#[test]
fn an_embedded_default_participates_in_an_outer_disjunction_intersection() {
    assert_eq!(
        export(
            r#"
        number: {*1 | {a: 1}} & (int | {a: 1})
        object: {*{a: 1} | 2} & (int | {a: 1})
        "#
        ),
        json!({"number":1,"object":{"a":1}}),
    );
}

#[test]
fn a_refinement_keeps_the_fields_of_a_referenced_definition() {
    assert_eq!(
        export(
            "#Config: {pod: _, purpose?: string}
            #Workload: {
                #config: #Config
                let cfg = #config & {pod: {ready: true}}
                out: cfg.pod
            }
            x: (#Workload & {#config: {}}).out",
        ),
        json!({"x":{"ready":true}})
    );
    assert_eq!(
        export(
            r#"#Workflow~(Y): #Step: (Y.steps & {x: {}}).x
            #Workflow: null | {steps: [string]: {uses?: string}}
            out: #Workflow.#Step & {uses: "build"}"#,
        ),
        json!({"out":{"uses":"build"}})
    );
    for extension in [
        "#Base\n#Alias: {}",
        "{}\n#Alias: #Base",
        "#Base & {}",
        "(#Base & {})\n#Alias: {}",
        "{}\n#Alias: ({} & #Base)",
        "(#Base & _)\n#Alias: {}",
    ] {
        let schema = format!("#Base: {{x?: int}}\n#Alias: {extension}");
        assert_eq!(
            export(&format!("{schema}\nout: #Alias & {{x: 1}}")),
            json!({"out":{"x":1}})
        );
        assert!(evaluate(&format!("{schema}\nout: #Alias & {{y: 1}}")).has_errors());
    }
}

#[test]
fn selecting_a_pattern_preserves_its_definition_and_refinements() {
    let schema = r#"
        #StepDef: {uses?: string}
        W~(Y): #Step: (Y.steps & {x: {}}).x
        W: {steps: [string]: #StepDef}
    "#;
    assert_eq!(
        export(&format!(r#"{schema}out: W.#Step & {{uses:"build"}}"#)),
        json!({"W":{"steps":{}}, "out":{"uses":"build"}})
    );
    assert!(evaluate(&format!("{schema}out: W.#Step & {{wrong: 2}}")).has_errors());
}

#[test]
fn an_external_refinement_does_not_close_an_open_sibling() {
    for declaration in ["[_]", "foo"] {
        let src = format!(
            r#"
                #T: {{_a: {declaration}: {{a: *0 | int, ...}}, concrete: _a}}
                s: #T & {{_a: {{foo: {{other: string}}}}, concrete: foo: other: "hello"}}
            "#
        );
        assert_eq!(
            export(&src),
            json!({"s":{"concrete":{"foo":{"a":0,"other":"hello"}}}})
        );
        let closed = src.replace(", ...", "");
        assert!(evaluate(&closed).has_errors(), "{closed}");
    }
}

#[test]
fn an_explicit_tail_opens_the_owning_declaration_only() {
    for base in [
        "#A: {x?: int, ...}\n#B: #A\n#B: {}",
        "#A: {x?: int, ...}\n#B: {#A}",
        "#B: {x?: int}\n#B: {...}",
    ] {
        assert_eq!(
            export(&format!("{base}\nout: #B & {{y: true}}")),
            json!({"out":{"y":true}})
        );
    }
    for closed in [
        "#A & #Open",
        "#A\n#B: #Open",
        "#A & {nest: {b?: int, ...}}",
        "#A\n#B: {nest: {b?: int, ...}}",
    ] {
        let schema =
            format!("#A: {{nest: {{a?: int}}}}\n#Open: {{nest: {{b?: int, ...}}}}\n#B: {closed}");
        let valid = format!("{schema}\nout: #B & {{nest: {{a: 1}}}}");
        assert_eq!(export(&valid), json!({"out":{"nest":{"a":1}}}));
        for field in ["b", "c"] {
            let invalid = format!("{schema}\nout: #B & {{nest: {{{field}: 1}}}}");
            assert!(evaluate(&invalid).has_errors(), "{invalid}");
        }
    }
}

#[test]
fn an_identity_comprehension_preserves_the_source_field_constraints() {
    let schema = r#"
        #Container: {env: [string]: {v: int, name: *"default" | string}}
        #All: {#Items: [_]: #Container, items: [for c in #Items {c}]}
    "#;
    let valid = format!("{schema}out: {{#All, #Items: {{item: {{env: key: {{v: 1}}}}}}}}");
    assert_eq!(
        export(&valid),
        json!({"out":{"items":[{"env":{"key":{"v":1, "name":"default"}}}]}})
    );
    let bad = valid.replace("v: 1", "v: 1, extra: true");
    assert!(evaluate(&bad).has_errors());
}

#[test]
fn regular_field_references_drop_only_inherited_closedness() {
    assert_eq!(
        export(
            "#X: {
                _a: foo: true
                _a: _ | close({y!: z?: _})
                _b: _a & {y: {}}
                concrete: _b.y
            }
            {#X}",
        ),
        json!({"concrete":{}})
    );
    for base in ["{x?: int} & _", "_ & {x?: int}", "{x?: int}\n#A: _"] {
        let source = format!("#A: {base}\nout: #A & {{other: 1}}");
        assert!(evaluate(&source).has_errors(), "{source}");
    }
}

#[test]
fn list_definitions_close_prefix_and_tail_elements_together() {
    for list in [
        "[{a?: int}]",
        "[...{a?: int}]",
        "[{a?: int}] & [{}]",
        "[{a?: int} & {}]",
        "[if true {{a?: int}}]",
        "[{a?: int} | {other?: string}]",
    ] {
        let schema = format!("#L: {list}\n");
        assert_eq!(
            export(&format!("{schema}v: #L & [{{a: 1}}]")),
            json!({"v":[{"a":1}]})
        );
        let invalid = format!("{schema}v: #L & [{{b: 2}}]");
        assert!(evaluate(&invalid).has_errors(), "{invalid}");
    }
    for list in [
        "[{a?: int, ...}]",
        "[...{a?: int, ...}]",
        "[{a?: int}]\n#L: [{b?: int}]",
    ] {
        assert_eq!(
            export(&format!("#L: {list}\nv: #L & [{{b: 2}}]")),
            json!({"v":[{"b":2}]})
        );
    }
    let bad = evaluate("#L: [{a: 1}]\nfor item in #L {v: item.missing}");
    assert!(bad.has_errors());
}

#[test]
fn close_contributes_labels_without_permitting_additions() {
    for schema in [
        "close({a?: int}) & {b?: int}",
        "{b?: int} & close({a?: int})",
    ] {
        let source = format!("#C: {schema}");
        assert_eq!(
            export(&format!("{source}\nout: #C & {{a: 1}}")),
            json!({"out":{"a":1}})
        );
        assert!(evaluate(&format!("{source}\nout: #C & {{b: 1}}")).has_errors());
    }
}

#[test]
fn lists_embedded_beside_definitions_materialize_lazy_elements() {
    let schema = "#Row: {x: >0}\n#Rows: [...#Row]\n#Rows\n";
    assert_eq!(
        export(&format!("{schema}[{{x: 3}}, {{x: 5}}]")),
        json!([{"x": 3}, {"x": 5}])
    );
    assert!(evaluate(&format!("{schema}[{{x: 0}}]")).has_errors());
    assert_eq!(
        export("#L: [...=~\"^x\" | string]\n#L\n[\"x\", \"y\"]"),
        json!(["x", "y"])
    );
}

#[test]
fn embedded_selections_close_only_their_inherited_children() {
    for selected in ["src.entry", "src[\"entry\"]", "for _ in [1] {src.entry}"] {
        let base = format!(
            "src: entry: x: {{a: 1}}\n#S: {{env: \"dev\", {selected}}}\ncopy: src.entry & {{x: b: 2}}\n"
        );
        let value = export(&format!("{base}out: #S"));
        assert_eq!(value["copy"]["x"], json!({"a":1, "b":2}));
        assert_eq!(value["out"], json!({"env":"dev", "x":{"a":1}}));
        for extra in ["other: 1", "x: b: 2"] {
            let input = format!("{base}out: #S & {{{extra}}}");
            assert!(evaluate(&input).has_errors(), "{input}");
        }
        let opened = base.replace("entry: x: {a: 1}", "entry: {x: {a: 1}, ...}");
        assert_eq!(
            export(&format!("{opened}out: #S & {{other: 1}}"))["out"]["other"],
            1
        );
    }
}

#[test]
fn conditional_fields_are_specific_to_the_selected_disjunct() {
    for arms in [
        r#"{kind:"a"} | *{kind:"b"}"#,
        r#"*{kind:"b"} | {kind:"a"}"#,
        r#"_a | *_b"#,
    ] {
        let base = format!(
            r#"_a: {{kind:"a"}}
            _b: {{kind:"b"}}
            value: {{
                kind: *"a" | "b"
                {arms}
                if kind == "a" {{a: true}}
                if kind == "b" {{b: kind + "!"}}
            }}"#
        );
        assert_eq!(export(&base)["value"], json!({"kind":"b","b":"b!"}));
        assert_eq!(
            export(&format!("{base}\nvalue: kind: \"a\""))["value"],
            json!({"kind":"a","a":true})
        );
        assert_eq!(
            export(&base.replace("b: kind + \"!\"", "b: _|_"))["value"],
            json!({"kind":"a","a":true})
        );
    }
}

#[test]
fn iteration_includes_later_comprehension_fields() {
    for items in ["{}", "{existing: 3}"] {
        for producer in [
            "if a.ready {a: items: next: 5}",
            "for k,v in {next: 5} {a: items: (k): v}",
        ] {
            let input = format!(
                "a: {{ready: true, items: {items}, results: {{}}}}\nfor k,v in a.items {{a: results: (k): v}}\n{producer}"
            );
            let obj = &export(&input)["a"];
            assert_eq!(obj["results"], obj["items"], "{input}");
            assert_eq!(obj["results"]["next"], 5);
        }
    }
}

#[test]
fn local_and_referenced_conditionals_use_their_respective_order() {
    let value = export(
        r#"
        import "encoding/json"
        #S: {
            items: [for x in [1] {
                z: x
                if true {a: 2}
            }]
            deps: {
                if true {z: 1, b: 2}
                if true {a: 3, c: 4}
                for k, v in {e: 5} {(k): v}
            }
        }
        local: json.Marshal({z: 1, if true {a: 2}})
        svc: #S & {}
        out: json.Marshal(svc.deps)
        item: json.Marshal(svc.items[0])
    "#,
    );
    assert_eq!(value["local"], r#"{"z":1,"a":2}"#);
    assert_eq!(value["out"], r#"{"a":3,"c":4,"z":1,"b":2,"e":5}"#);
    assert_eq!(value["item"], r#"{"a":2,"z":1}"#);
}

#[test]
fn conditions_observe_later_constraints_through_local_fields_and_lets() {
    for producer in [r#"if yes {p:"i"}"#, r#"for v in ["i"] {p:v}"#] {
        for initial in [r#"p:*"j" | string"#, r#"p?:"i""#, "p:string"] {
            for reader in [
                r#"a:[if p=="i" {1}], b:len(a)==1, if b {ok:true}"#,
                r#"let selected=p=="i", if selected {ok:true}"#,
                r#"if yes if p=="i" {ok:true}"#,
            ] {
                for (left, right) in [(producer, reader), (reader, producer)] {
                    let src = format!("yes:true, {initial}, {left}, {right}");
                    assert_eq!(export(&src)["ok"], true, "{src}");
                }
            }
        }
    }
}

#[test]
fn bottom_guards_observe_late_conflicts_in_indirect_dependencies() {
    // cuelang.org/issue/4533. A guard on u must not leave an earlier value
    // cached in cfg after p is constrained by the sibling comprehension.
    for (value, expected) in [("i", json!({"ok":true})), ("j", json!({}))] {
        let src = format!(
            r#"
            _p: {{
                p: "i"
                cfg: [if p == "i" {{{{s: 2}}}}][0]
                u: cfg.s > 1
                sel: {{if !u {{}}}}
                if u {{}}
            }}
            let L = _p & {{if true {{p: "{value}"}}}}
            out: {{if L.sel != _|_ {{ok: true}}}}
        "#
        );
        assert_eq!(export(&src)["out"], expected, "{src}");
    }
}

#[test]
fn missing_selectors_wait_for_incomplete_comprehensions_in_closed_structs() {
    for schema in [
        "#X: {flag: FLAG, if flag {a:1}}",
        "#X: close({flag: FLAG, if flag {a:1}})",
    ] {
        let input = format!("{schema}\nresult: #X.a");
        let incomplete = evaluate(&input.replace("FLAG", "bool"));
        assert!(!incomplete.has_errors(), "{input}");
        assert!(export_json(&incomplete.value).is_err());
        assert!(evaluate(&input.replace("FLAG", "false")).has_errors());
        assert_eq!(export(&input.replace("FLAG", "true"))["result"], 1);
    }
}

#[test]
fn comprehension_clauses_reject_incompatible_types_before_becoming_concrete() {
    for input in ["int", "number", ">0", "string", "bytes", "!=2", "*int | {}"] {
        for body in [
            "for x in a {v: x}",
            "out: [for x in a {x}]",
            "if a {ok: true}",
            "out: [if a {1}]",
        ] {
            let source = format!("a: {input}\n{body}");
            let result = evaluate(&source);
            let errors = result.value.collect_errors();
            assert!(
                errors
                    .iter()
                    .any(|e| e.kind == rscue_core::BottomKind::EvalError),
                "{source} {errors:?}"
            );
        }
    }
    for source in [
        "a: bool, if a {x: 1}",
        "a: _, out: [for v in a {v}]",
        "a: !=null, if a {x: 1}",
        "a: int | {}, for x in a {v: x}",
    ] {
        assert!(!evaluate(source).has_errors(), "{source}");
    }
    assert!(evaluate("a: bool, for x in a {v: x}").has_errors());
}

#[test]
fn comprehensions_may_refine_observed_fields_without_adding_keys() {
    let sources = [
        (
            "a: {x: 1, for k, v in a {(k+\"q\"): v}}",
            "adding field xq not allowed",
        ),
        (
            r#"repos: cue: trybot: true
           for n, r in repos if r.trybot {repos: "\(n)-trybot": trybot:false}"#,
            "field set was already iterated over",
        ),
        (
            "a: {x: {y: 1}, for k,v in a if len(v)>0 {(k): {z: 1}}}",
            "field set was already referenced",
        ),
    ];
    for (source, expected) in sources {
        let result = evaluate(source);
        let errors = result.value.collect_errors();
        assert!(
            errors.iter().any(|e| e.message.contains(expected)),
            "{source} {errors:?}"
        );
    }
    assert_eq!(
        export("a: {x: 1, for k, v in a {(k):v}}"),
        json!({"a":{"x":1}})
    );
    assert_eq!(
        export("a: {x: int, for k, v in a {(k):1}}"),
        json!({"a":{"x":1}})
    );
    assert_eq!(
        export("a: {x: {y: 1}, for k, v in a {let next = v.y + 1, (k): z: next}}"),
        json!({"a":{"x":{"y":1,"z":2}}})
    );
}

#[test]
fn missing_required_labels_do_not_contribute_values_or_length() {
    assert_eq!(
        export("_a: {x!:int,y?:bool,z:3}, n:len(_a)"),
        json!({"n":1})
    );
    let result = evaluate("a: {x!:int, for v in a {x: {z:1}}}");
    assert!(!result.has_errors(), "{:?}", result.value.collect_errors());
    assert!(export_json(&result.value).is_err());
    assert_eq!(
        export("a: {x!: int, x:1}, b:[for v in a {v}], n:len(a)"),
        json!({"a":{"x":1},"b":[1],"n":1})
    );
}

#[test]
fn conditions_depending_on_their_own_field_set_remain_incomplete() {
    for input in [
        "if bool {x: 1}",
        "v: {for item in _ {a: item}}",
        "a: {x: 1}, if len(a) == 0 {a: y:2}",
        "a: {x: 1, if len(a) > 0 {y:2}}",
        "a: {}, n: len(a), if n>0 {a:x:1}",
    ] {
        let result = evaluate(input);
        assert!(
            !result.has_errors(),
            "{input} {:?}",
            result.value.collect_errors()
        );
        assert!(export_json(&result.value).is_err(), "{input}");
    }
    assert_eq!(
        export("a:x:1, if len(a)>0 {out:42}"),
        json!({"a":{"x":1},"out":42})
    );
    assert_eq!(export("a:{x:1, if len(a)>0 {x:1}}"), json!({"a":{"x":1}}));
}

#[test]
fn embeddings_propagate_late_conjuncts_in_both_directions() {
    let expected = json!({
        "a": {"b":{"v":1, "a":{"w":2}, "y":5}, "x":2, "w":2},
        "b": {"a":{"x":2, "b":{"y":5}, "w":2}, "v":1, "y":5},
        "v": 1, "w": 2, "x": 2, "y": 5,
    });
    for order in ["a, b", "b, a"] {
        let src = format!("a: {{b: {{v: 1, a: w: 2}}}}\nb: {{a: {{x: 2, b: y: 5}}}}\n{order}");
        assert_eq!(export(&src), expected);
        assert!(evaluate(&format!("{src}\ny: 3")).has_errors());
    }
}

#[test]
fn embedded_selectors_observe_new_declarations_in_the_base() {
    let src = "e: {}, c: d: e: f: 1, c.d, c: d: c: d: e: g: 2";
    assert_eq!(
        export(src),
        json!({
            "e":{"f":1,"g":2},
            "c":{"d":{"e":{"f":1,"g":2},"c":{"d":{"e":{"g":2}}}}}
        })
    );
    assert!(evaluate(&format!("{src}, e: g: 1")).has_errors());
    let src = "a: b: x: y: v: 1, x: y: a: b: w: 2, a.b, x.y";
    let v = export(src);
    assert_eq!(v["v"], 1);
    assert_eq!(v["w"], 2);
}

#[test]
fn stream_marshaling_defers_non_concrete_arguments() {
    for pkg in ["json", "yaml"] {
        for arg in ["bool", "int", "float", "number", "bytes", "string"] {
            let src = format!("import \"encoding/{pkg}\"\nx: {pkg}.MarshalStream({arg})");
            let out = evaluate(&src);
            assert!(!out.has_errors(), "{src}");
            assert!(export_json(&out.value).is_err(), "{src}");
        }
        for arg in ["1", "false", r#""bad""#, "{x: int}"] {
            let src = format!("import \"encoding/{pkg}\"\nx: {pkg}.MarshalStream({arg})");
            assert!(evaluate(&src).has_errors(), "{src}");
        }
        for arg in ["_s", "[_s]", "{child: _s}"] {
            let src = format!(
                "import \"encoding/{pkg}\"\n_b: bool, _s: {{if _b {{x:1}}}}, out: {pkg}.Marshal({arg})"
            );
            let out = evaluate(&src);
            assert!(!out.has_errors(), "{src}");
            assert!(export_json(&out.value).is_err(), "{src}");
        }
    }
}

#[test]
fn pattern_templates_survive_disjunction_normalization() {
    for (left, right) in [("int", "string"), ("string", "int")] {
        let source = format!(
            r#"x: ({{[string]: [...{left}]}} | {{[string]: [...{right}]}}) & ({{p: ["hi"]}} | null)"#
        );
        assert_eq!(export(&source), json!({"x":{"p":["hi"]}}));
    }
    let ambiguous = evaluate("x: ({[string]: int} | {[string]: number}) & {p: 1}");
    assert!(!ambiguous.has_errors());
    assert!(export_json(&ambiguous.value).is_err());
    assert_eq!(
        export("x: ({[string]: [...{a: int}]} | {[string]: [...{a: int}]}) & {p: [{a: 1}]}"),
        json!({"x":{"p":[{"a":1}]}})
    );
}

#[test]
fn the_default_alone_does_not_identify_a_nested_choice() {
    for choice in ["{a: 1} | {a: *1 | 2}", "{a: *1 | 2} | {a: 1}"] {
        let ambiguous = evaluate(&format!("x: {choice}"));
        assert!(!ambiguous.has_errors());
        assert!(export_json(&ambiguous.value).is_err());
        assert_eq!(
            export(&format!("x: {choice}\nx: a: 2")),
            json!({"x":{"a":2}})
        );
    }
    assert_eq!(export("x: {a: *1 | 2} | {a: 2 | *1}"), json!({"x":{"a":1}}));
}

#[test]
fn opening_a_choice_preserves_the_original_definition() {
    let schema = r#"
        #A: {a: int}
        #C: {c: string}
        #Pick: *#A | #C
        #Metadata: {
            (#A | {})...
            (#C | {})...
        }
        combined: #Metadata & {a: 1, c: "y"}
        chosen: #Pick... & {a: 1, other: true}
    "#;
    assert_eq!(
        export(schema),
        json!({"combined":{"a":1,"c":"y"},"chosen":{"a":1,"other":true}})
    );
    assert!(evaluate(&format!("{schema}\nclosed: #Pick & {{a: 1, other: true}}")).has_errors());
}

#[test]
fn embedded_choices_share_closedness_and_keep_surviving_defaults() {
    let schema = r#"
        #T: {
            *{} | {a: string} | {b: string}
            *{} | {c: int} | {d: int}
            *{} | {e: bool}
        }
        x: #T & {a: "hello"}
        y: #T & {b: "world", e: false}
        z: #T & {d: 42}
    "#;
    assert_eq!(
        export(schema),
        json!({"x":{"a":"hello"},"y":{"b":"world","e":false},"z":{"d":42}})
    );
    for invalid in ["{f: true}", "{d: false}", "{c: 1, extra: 2}"] {
        assert!(evaluate(&format!("{schema}\nw: #T & {invalid}")).has_errors());
    }
}

#[test]
fn equivalent_paths_can_supply_different_defaults() {
    assert_eq!(
        export(
            r#"
            #T: {
                *{} | {a: int} | {b: int}
                *{} | {c: 1} | {d: 1}
                *{} | {a: 1} | {z: 1}
            }
            x: #T & {a: 1, c: 1}
            "#,
        ),
        json!({"x":{"a":1,"c":1}})
    );
    let conflict = evaluate("x: {*{a: 1} | {a: 2}, *{a: 2} | {a: 1}}");
    assert!(!conflict.has_errors());
    assert!(export_json(&conflict.value).is_err());
}

#[test]
fn a_later_conjunct_can_break_a_cycle_in_a_non_default_branch() {
    let schema = r#"
        #A: {a: b * 12, b: a / 12}
        x: #A & {b: 1000.0}
        y: #A | *x
        y: b: x.b * 0.7
    "#;
    let value = export(schema);
    assert_eq!(value["x"]["a"].as_f64(), Some(12_000.0));
    assert_eq!(value["y"]["a"].as_f64(), Some(8_400.0));
    assert_eq!(value["y"]["b"].as_f64(), Some(700.0));
    assert!(evaluate(&format!("{schema}\ny: a: 123")).has_errors());
}

#[test]
fn equivalent_open_and_closed_choices_keep_the_more_permissive_branch() {
    for choice in [
        "close({a: 1}) | {a: 1}",
        "{a: 1} | close({a: 1})",
        "*close({a: 1}) | {a: 1, ...}",
        "{a: 1, b?: _|_} | close({a: 1})",
    ] {
        assert_eq!(export(&format!("x: {choice}")), json!({"x":{"a":1}}));
        assert_eq!(
            export(&format!("x: {choice}\nx: c: 3")),
            json!({"x":{"a":1,"c":3}})
        );
    }
    assert_eq!(
        export("x: {b: close({a: 1})} | {b: {a: 1}}"),
        json!({"x":{"b":{"a":1}}})
    );
    let opposing = evaluate("x: {b: close({a: 1}), c: {a: 1}} | {b: {a: 1}, c: close({a: 1})}");
    assert!(export_json(&opposing.value).is_err());
}

#[test]
fn deferred_optional_constraints_may_be_equivalent_or_forbid_a_field() {
    for rule in ["_|_", "int & string", "int | string", "[...int]", "a"] {
        let src = format!("x: {{a: 1, b?: {rule}}} | {{a: 1, b?: {rule}}}");
        assert_eq!(export(&src), json!({"x":{"a":1}}));
    }
    let x = "x: {a: 1, b?: int & string} | close({a: 1})";
    assert_eq!(export(x), json!({"x":{"a":1}}));
    assert!(evaluate(&format!("{x}\nx: b: 2")).has_errors());
    for choice in [
        "{a: 1} | {a: 1, b?: _|_}",
        "{a: 1, b?: int} | {a: 1, b?: string}",
        "{a: 1, b?: int} | close({a: 1})",
    ] {
        let result = evaluate(&format!("x: {choice}"));
        assert!(!result.has_errors());
        assert!(export_json(&result.value).is_err());
    }
}

#[test]
fn repeated_choices_are_selected_once_without_conflating_different_values() {
    let repeated = "x: #Kind\n".repeat(15);
    let source = |kind| {
        format!(
            r#"#Kind: *{{kind: "a"}} | {{kind: "b"}}
x: {{kind: "{kind}"}}
{repeated}"#
        )
    };
    assert_eq!(export(&source("b")), json!({"x":{"kind":"b"}}));
    assert!(evaluate(&source("c")).has_errors());
    let independent = r#"
        #A: {kind:"a"} | {kind:"b"}
        #B: {kind:"b"} | {kind:"c"}
        x: {} & #A & #B & #A
    "#;
    assert_eq!(export(independent), json!({"x":{"kind":"b"}}));
}

#[test]
fn repeated_recursive_patterns_constrain_all_fields_at_each_level() {
    // CUE issue 1684. The second declaration adds a distinct constraint
    // to the leaf. Repeated references to the resulting choice are shared.
    let schema = r#"
        #Leaf: {id: string}
        #Tree: #Leaf | {[string]: #Tree}
        #Leaf: {checksum: int}
        #Tree: #Leaf | {[string]: #Tree}
        out: #Tree & {a: b: c: {id: "foo", checksum: 42}}
    "#;
    assert_eq!(
        export(schema),
        json!({"out":{"a":{"b":{"c":{"id":"foo","checksum":42}}}}})
    );
    assert!(evaluate(&schema.replace("checksum: 42", "checksum: false")).has_errors());
    assert!(evaluate(&schema.replace("id: \"foo\"", "id: 42")).has_errors());
}

#[test]
fn dynamic_labels_wait_for_sibling_writers_before_selecting_a_default() {
    for writer in [
        r#"if true {key:"a"}"#,
        r#"for v in ["a"] {key:v}"#,
        r#"("key"):"a""#,
    ] {
        for fields in [
            format!(r#"(key): 42, {writer}"#),
            format!(r#"{writer}, (key):42"#),
        ] {
            let src = format!(r#"x: {{key:*"old"|string, {fields}, "key-\(key)": 5}}"#);
            assert_eq!(
                export(&src),
                json!({"x":{"key":"a","a":42,"key-a":5}}),
                "{src}"
            );
        }
    }
    assert_eq!(
        export(r#"x: {key:*"old"|string, if false {key:"a"}, (key):42}"#),
        json!({"x":{"key":"old","old":42}})
    );
    assert_eq!(
        export(r#"x: {key:string, let k = key, (k):42, if true {key:"a"}}"#),
        json!({"x":{"key":"a","a":42}})
    );
}

#[test]
fn dynamic_labels_distinguish_unknown_keys_from_invalid_values() {
    for value in ["string", "int", "_", r#""a"|"b""#] {
        let src = format!("_s:{value}\nx:{{(_s):42}}");
        let result = evaluate(&src);
        assert!(!result.has_errors(), "{src}");
        assert!(export_json(&result.value).is_err(), "{src}");
    }
    for value in ["null", "3", "false", "true", "1.5", "[1]", "{}", "'a'"] {
        let src = format!("_s:{value}\nx:{{(_s):42}}");
        assert!(evaluate(&src).has_errors(), "{src}");
    }
    // CUE issue 2176. A partial comprehension source cannot be treated as
    // an empty collection, which would make the first index a hard error.
    for clause in [r#"(_s):4"#, "if _g {b:1}", "for k, v in _a {(k):v}"] {
        let src = format!("_s:string\n_g:bool\n_a:_\n_x:{{{clause}}}\ny:[for _,v in _x {{v}}][0]");
        let result = evaluate(&src);
        assert!(!result.has_errors(), "{src}");
        assert!(export_json(&result.value).is_err(), "{src}");
    }
}

#[test]
fn list_comparators_support_boolean_checks_and_deferred_constraints() {
    let source = r#"
        import "list"
        _by: {x: _, y: _, less: x.n < y.n}
        _items: [{n:2, v:"a"}, {n:1, v:"b"}, {n:2, v:"c"}]
        ordered: list.Sort(_items, _by) & list.IsSorted(_by)
        check: list.IsSorted(_items, _by)
        reversed: list.IsSorted(list.Descending) & [3, 2, 2]
        small: [1] & list.IsSorted({x:int, y:int, less:x>y})
    "#;
    assert_eq!(
        export(source),
        json!({
            "ordered":[{"n":1,"v":"b"},{"n":2,"v":"a"},{"n":2,"v":"c"}],
            "check":false, "reversed":[3,2,2], "small":[1]
        })
    );
    for expression in [
        "[2,1] & list.IsSorted(list.Ascending)",
        "list.IsSorted({x:int, y:int, less:x<y}) & [2,1]",
        r#"list.IsSorted([1,"a"], list.Ascending)"#,
        "list.Sort([], {less:false})",
        "list.IsSorted([], {x:_,y:_,less?:bool})",
        "[1] & list.IsSorted({x:_, y!:int, less:true})",
        "[] & list.IsSorted({})",
    ] {
        let src = format!("import \"list\"\nx: {expression}");
        assert!(evaluate(&src).has_errors(), "{src}");
    }
    let open = evaluate("import \"list\"\nx: list.IsSorted({x:int, y:int, less:x<y})");
    assert!(!open.has_errors());
    assert!(export_json(&open.value).is_err());
}

#[test]
fn only_viable_default_groups_constrain_the_result() {
    for (left, right, expected) in [
        (
            "*null | string",
            r#"string | *"fallback""#,
            json!("fallback"),
        ),
        ("*1 | 2 | 3", "*2 | 3", json!(2)),
        ("*[string] | [int]", "*[1] | [2]", json!([1])),
        ("*null | {a:int}", "*{a:1} | {a:2}", json!({"a":1})),
    ] {
        for (a, b) in [(left, right), (right, left)] {
            let source = format!("out: ({a}) & ({b})");
            assert_eq!(export(&source), json!({"out":expected}), "{source}");
        }
    }
    for source in [
        "out: (*1 | 2) & (*2 | 1)",
        "out: (*null | int) & (*1 | *2 | int)",
        "out: (*null | 1 | 2) & (*false | 1 | 2)",
    ] {
        let result = evaluate(source);
        assert!(!result.has_errors(), "{source}");
        assert!(export_json(&result.value).is_err(), "{source}");
    }
}

#[test]
fn unresolved_calls_can_obtain_a_function_from_a_later_conjunct() {
    let src = r#"
        import "strings"
        #F: { _fn: _, a: string, b: _fn(a) }
        x: #F & { _fn: strings.ToUpper, a: "foo" }
        _choice: *strings.ToLower | strings.ToUpper
        y: _choice("HELLO")
        z: (_choice & strings.ToUpper)("hello")
        joined: ((_ | strings.ToUpper) & strings.ToUpper)("word")
        reused: (strings.ToUpper | strings.ToUpper)("twice")
    "#;
    assert_eq!(
        export(src),
        json!({
            "x":{"a":"foo","b":"FOO"},
            "y":"hello",
            "z":"HELLO",
            "joined":"WORD",
            "reused":"TWICE"
        })
    );
    for callee in ["_", "(1 | 2)"] {
        let result = evaluate(&format!("_f: {callee}\nout: _f(1)"));
        assert!(!result.has_errors(), "{callee}");
        assert!(export_json(&result.value).is_err());
    }
    for callee in ["int", "false", "string", "{}", "[]"] {
        assert!(
            evaluate(&format!("_f: {callee}\nout: _f(1)")).has_errors(),
            "{callee}"
        );
    }
}

#[test]
fn a_cyclic_absence_test_stays_pending_after_a_sibling_yields() {
    let src = r#"
        p: {
            Y: {name: "first"}
            X: #P.name + #P.port
            #P: {
                if Y.name != _|_ {name: Y.name}
                if Y.port == _|_ {port: ""}
            }
            Y: {if #M.port != _|_ {port: #M.port}}
            #M: {port: X}
        }
    "#;
    let result = evaluate(src);
    assert!(!result.has_errors(), "{:?}", result.value.collect_errors());
    assert!(export_json(&result.value).is_err());
}

#[test]
fn an_instantiated_projection_can_fill_a_field_with_its_own_schema() {
    let schema = r#"
        #Service: {ci: {pipelines: {enabled: true}}}
        _service: #Service & {}
        #CI: {providers?: [string], pipelines?: {enabled: bool}}
        #Project: {ci?: {#CI}}
        #Project
        ci: providers: ["example"]
        ci: _service.ci
    "#;
    assert_eq!(
        export(schema),
        json!({"ci":{"providers":["example"],"pipelines":{"enabled":true}}})
    );
    for extra in [
        "ci: typo: 1",
        "ci: providers: [2]",
        "ci: pipelines: typo: 1",
    ] {
        assert!(
            evaluate(&format!("{schema}\n{extra}")).has_errors(),
            "{extra}"
        );
    }
    for explicit in ["#Inner", "close({pipelines: {enabled: true}})"] {
        let src = schema.replace(
            "#Service: {ci: {pipelines: {enabled: true}}}",
            &format!("#Inner: {{pipelines: {{enabled: true}}}}\n#Service: {{ci: {explicit}}}"),
        );
        assert!(evaluate(&src).has_errors(), "{src}");
    }
}

#[test]
fn delayed_fields_keep_the_position_of_the_iteration_that_produced_them() {
    let value = export(
        r#"
        import "encoding/json"
        out: json.Marshal({
            for n in ["web", "docs"] {
                "\(n)_inputs": 0
                if n == "web" {"\(n)_touched": 1}
            }
            base: 2
        })
        solo: json.Marshal({
            for n in ["web", "docs"] {
                "\(n)_inputs": 0
                if n == "web" {"\(n)_touched": 1}
            }
        })
        "#,
    );
    assert_eq!(
        value["out"],
        r#"{"web_inputs":0,"web_touched":1,"docs_inputs":0,"base":2}"#
    );
    assert_eq!(
        value["solo"],
        r#"{"web_inputs":0,"web_touched":1,"docs_inputs":0}"#
    );
}

#[test]
fn a_result_definition_can_receive_a_projected_literal_in_either_order() {
    let input = r#"
        #F: {in!: int, out: {_x: in}}
        #Result: {_x?: int, result: *(_x + 10) | -1}
        _inst: #F & {in: 2}
    "#;
    for expr in [
        "(#F & {in:2}).out & #Result",
        "#Result & (#F & {in:2}).out",
        "_inst.out & #Result",
        "#Result & _inst.out",
    ] {
        assert_eq!(
            export(&format!("{input}\nv: {expr}")),
            json!({"v":{"result":12}}),
            "{expr}"
        );
        assert!(
            evaluate(&format!("{input}\nv: {expr} & {{typo:1}}")).has_errors(),
            "{expr}"
        );
    }
    for explicit in ["#Inner", "close({_x: in})"] {
        let input = input.replace("out: {_x: in}", &format!("out: {explicit}"));
        assert!(
            evaluate(&format!(
                "{input}\n#Inner: {{_x: 2}}\nv: _inst.out & #Result"
            ))
            .has_errors()
        );
    }
}

#[test]
fn reclose_restores_the_strongest_spread_without_closing_the_source() {
    for (spread, top, nested) in [
        ("plain...", true, true),
        ("shallow...", false, true),
        ("close({a: {}})...", false, true),
        ("#D...", false, false),
        ("let alias = #D, alias...", false, false),
        ("held...", false, false),
        ("#Outer.field...", false, false),
        ("opened.field...", false, false),
        ("shallow..., #D...", false, false),
        ("#D..., shallow...", false, false),
        ("close({#D..., x: 1})...", false, false),
    ] {
        let source = format!(
            "
            #D: {{a: {{}}}}
            #Outer: {{field: #D}}
            opened: {{#Outer...}}
            plain: {{a: {{}}}}
            shallow: close({{a: {{}}}})
            held: #D
            v: __reclose({{{spread}, b: {{n: 1}}}})
            original: plain & {{untouched: true}}
        "
        );
        let json = export(&source);
        assert_eq!(json["original"]["untouched"], true);
        assert_eq!(json["v"]["b"]["n"], 1);
        for (extension, allowed) in [("z: 1", top), ("b: {z: 1}", nested), ("a: {z: 1}", nested)] {
            let src = format!("{source}\nout: v & {{{extension}}}");
            let out = evaluate(&src);
            assert_eq!(
                !out.has_errors(),
                allowed,
                "{src}: {:?}",
                out.value.collect_errors()
            );
            if !allowed {
                assert!(
                    out.value
                        .collect_errors()
                        .iter()
                        .any(|e| e.message.contains("not allowed")),
                    "{src}"
                );
            }
        }
    }
}

#[test]
fn reclose_handles_alternatives_defaults_scalars_and_explicit_close() {
    assert_eq!(
        export(
            r#"
            #D: {a: 1}
            #N: 1
            v: __reclose({(*#D | {})..., b: 2})
            extended: v & {c: 3}
            scalar: __reclose({#N...})
            list: __reclose([1, 2])
            empty: __reclose({}) & {z: 1}
        "#
        ),
        json!({"v":{"a":1,"b":2},"extended":{"b":2,"c":3},"scalar":1,"list":[1,2],"empty":{"z":1}})
    );
    for value in ["__reclose(close({#D...}))", "close(__reclose({#D...}))"] {
        let schema = format!("#D: {{a: {{}}}}\nv: {value}");
        assert!(!evaluate(&schema).has_errors());
        for bad in ["z: 1", "a: {z: 1}"] {
            assert!(
                evaluate(&format!("{schema}\nout: v & {{{bad}}}")).has_errors(),
                "{value}: {bad}"
            );
        }
    }
    for invalid in [
        "__reclose(1)",
        "__reclose(len([]))",
        "__reclose(#D)",
        "__closeAll(#D)",
    ] {
        let out = evaluate(&format!("#D: {{}}\nv: {invalid}"));
        assert!(
            out.value.collect_errors().iter().any(|e| e
                .message
                .contains("argument must be a struct or list literal")),
            "{invalid}: {:?}",
            out.value.collect_errors()
        );
    }
}

#[test]
fn a_spread_definition_can_wait_for_a_guard_input() {
    for spread in [
        "#D...",
        "let alias = #D, alias...",
        "held...",
        "close({k: int})...",
    ] {
        for wrapper in [
            "__reclose({body})",
            "close(__reclose({body}))",
            "__reclose(close({body}))",
        ] {
            let call = wrapper.replace("body", &format!("{spread}, k: _, if k == 1 {{y: 1}}"));
            let src =
                format!("#D: {{k: int, y?: int}}\nheld: #D & {{k: 1}}\nresult: {call} & {{k: 1}}");
            assert_eq!(export(&src)["result"], json!({"k": 1, "y": 1}), "{src}");
            assert!(
                evaluate(&format!("{src}\nresult: z: 2")).has_errors(),
                "{src}"
            );
        }
    }
}

#[test]
fn an_explicit_tail_on_a_spread_is_distinct_from_a_literal_tail() {
    for op in ["__reclose", "__closeAll"] {
        let base = format!("#O: {{a: {{}}, ...}}\n#D: {{a: {{}}}}\nx: {op}({{#O..., b: {{}}}})");
        assert!(evaluate(&format!("{base}\nx: a: z: 1")).has_errors());
        assert_eq!(
            export(&format!("{base}\nx: b: z: 1"))["x"]["b"],
            json!({"z":1})
        );
        let direct = format!("#D: {{a: {{}}}}\nx: {op}({{#D..., b: {{}}, ...}}) & {{b: {{z:1}}}}");
        assert!(evaluate(&direct).has_errors(), "{direct}");
    }
}

#[test]
fn a_shared_list_tail_cannot_accumulate_fields_from_its_elements() {
    let src = r#"
        schema: {
            #Step: {name?: string, value?: string}
            #Job: {steps!: [#Step, ...#Step]}
        }
        #Task: {
            schema.#Step
            #key!: string
            value: "item \(#key)"
        }
        #Build: schema.#Job & {steps: [
            {name: "start"},
            {name: "a", #Task & {#key: "a"}},
            {name: "b", #Task & {#key: "b"}},
        ]}
        out: schema.#Job & #Build
    "#;
    assert_eq!(
        export(src)["out"]["steps"],
        json!([
            {"name": "start"},
            {"name": "a", "value": "item a"},
            {"name": "b", "value": "item b"}
        ])
    );
    // The items are independent, but two values for the same item still conflict.
    let conflicting = format!("{src}\nout: steps: [_, {{value: \"wrong\"}}, _]\n");
    assert!(evaluate(&conflicting).has_errors());
}

#[test]
fn list_element_order_uses_the_alias_site_for_nested_fields() {
    let data = export(
        r#"
        import "encoding/yaml"
        schema: {
            #Step: {params?: [string]: string}
            #Job: {steps!: [#Step, ...#Step]}
        }
        #Build: schema.#Job & {
            steps: [Base & {params: {third: "C", fourth: "D"}}]
        }
        out: yaml.Marshal(#Build)
        let Base = {params: {first: "A", second: "B"}}
        "#,
    );
    assert_eq!(
        data["out"],
        "steps:\n  - params:\n      first: A\n      second: B\n      third: C\n      fourth: D\n"
    );
}

#[test]
fn referencing_an_explicit_conjunction_keeps_both_field_orders() {
    // The two chains disagree, so the cycle is emitted in lexical order.
    let data = export(
        r#"
        import "encoding/yaml"
        #Fields: {z: string, a: string}
        #Job: #Fields & {a: "foo", z: "bar"}
        direct: yaml.Marshal(#Job)
        job: #Job
        alias: yaml.Marshal(job)
        "#,
    );
    assert_eq!(data["direct"], "a: foo\nz: bar\n");
    assert_eq!(data["alias"], data["direct"]);
}

#[test]
fn nested_refinements_cannot_extend_an_independently_closed_base() {
    for declaration in [
        "#D: #Base & {p?: {b?: int}}",
        "#D: {p?: {b?: int}} & #Base",
        "#D: #Base\n#D: {p?: {b?: int}}",
    ] {
        let src = format!("#Base: {{p?: {{a?: int}}}}\n{declaration}\nx: #D & ");
        assert_eq!(
            export(&format!("{src}{{p: {{a: 1}}}}"))["x"],
            json!({"p": {"a": 1}})
        );
        assert!(
            evaluate(&format!("{src}{{p: {{b: 2}}}}")).has_errors(),
            "{src}"
        );
    }
    let src = "#Base: {p?: {a?: int}}\n#Other: {p?: {b?: int}}\nx: #Base & #Other";
    assert_eq!(
        export(&format!("{src} & {{p: {{}}}}"))["x"],
        json!({"p": {}})
    );
    for field in ["a", "b"] {
        assert!(evaluate(&format!("{src} & {{p: {{{field}: 1}}}}")).has_errors());
    }
}

#[test]
fn references_to_ordinary_structs_contribute_to_one_closed_definition() {
    for declaration in [
        "_base: {a?: int}\n#D: _base & {b?: int}",
        "let Base = {a?: int}\n#D: Base & {b?: int}",
        "_data: cfg: {a?: int}\n#D: _data.cfg & {b?: int}",
        "_base: {a?: int}\n#D: _base\n#D: {b?: int}",
    ] {
        let src = format!("{declaration}\nx: #D & ");
        assert_eq!(
            export(&format!("{src}{{a: 1, b: 2}}"))["x"],
            json!({"a": 1, "b": 2})
        );
        for invalid in [r#"{a: "s"}"#, "{z: 1}"] {
            assert!(
                evaluate(&format!("{src}{invalid}")).has_errors(),
                "{src}{invalid}"
            );
        }
    }
    let aliases = "#Base: {a?: int}\nlet B = #Base\nlet C = B\n#D: C & {b?: int}";
    assert!(evaluate(&format!("{aliases}\nx: #D & {{b: 1}}")).has_errors());
}

#[test]
fn a_spread_and_an_open_child_obey_the_enclosing_definition() {
    let spread = "#Base: {p?: {a?: int}}\n#D: #Base... & {p?: {b?: int}}\nx: #D";
    assert_eq!(
        export(&format!("{spread} & {{p: {{a: 1, b: 2}}}}"))["x"]["p"],
        json!({"a": 1, "b": 2})
    );
    assert!(evaluate(&format!("{spread} & {{p: {{z: 1}}}}")).has_errors());
    assert_eq!(
        export("_base: {p?: {a?: int, ...}}\n#D: _base & {p?: {b?: int}}\nx: #D & {p: {z: 1}}")["x"],
        json!({"p": {"z": 1}})
    );
}

#[test]
fn repeated_definitions_recognize_their_own_comprehension_fields() {
    let data = export(
        r#"
        #Schema: {
            steps: main: {value: 1}
            for name, _ in steps {
                steps: (name): details: source: name
            }
        }
        items: [string]: #Schema
        items: build: #Schema & {}
    "#,
    );
    assert_eq!(
        data["items"]["build"]["steps"]["main"],
        json!({"value": 1, "details": {"source": "main"}})
    );
}
