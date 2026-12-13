//! Verify the behavior of generated constraints, independently of their formatting.
use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rscue"))
        .current_dir(dir)
        .env("CUE_REGISTRY", "none")
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn converted_conditionals_and_exclusive_unions_validate_documents() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("source.json"),
        r#"{
        "type": "object", "additionalProperties": false,
        "properties": {
            "kind": {"type": "string"},
            "x": {"oneOf": [{"type":"string"}, {"type":"integer", "minimum":1}]}
        },
        "required": ["kind","x"],
        "if": {"properties": {"kind": {"const":"a"}}},
        "then": {"properties":{"x":{"type":"integer"}}},
        "else": {"properties":{"x":{"type":"string"}}}
    }"#,
    )
    .unwrap();
    success(run(
        cwd,
        &[
            "def",
            "jsonschema:",
            "source.json",
            "-l",
            "#S:",
            "-o",
            "schema.cue",
        ],
    ));
    let generated = std::fs::read_to_string(cwd.join("schema.cue")).unwrap();
    assert!(generated.contains("matchN(1,") && generated.contains("matchIf("));
    for (data, valid) in [
        (r#"{"kind":"a","x":2}"#, true),
        (r#"{"kind":"b","x":"hello"}"#, true),
        (r#"{"kind":"b","x":1}"#, false),
        (r#"{"kind":"a","x":"hello"}"#, false),
        (r#"{"kind":"a","x":-1}"#, false),
        (r#"{"kind":"a","x":2,"extra":0}"#, false),
        (r#"{"kind":"a"}"#, false),
    ] {
        std::fs::write(cwd.join("data.json"), data).unwrap();
        for args in [
            &["vet", "-d", "#S", "schema.cue", "data.json"][..],
            &["vet", "jsonschema:", "source.json", "json:", "data.json"],
            &["export", "data.json", "jsonschema:", "source.json"],
        ] {
            let out = run(cwd, args);
            assert_eq!(
                out.status.success(),
                valid,
                "{data} {args:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if valid && args[0] == "export" {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
                    serde_json::from_str::<serde_json::Value>(data).unwrap()
                );
            }
        }
    }
}

#[test]
fn explicit_data_qualifiers_and_application_schemas_stay_data() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for (schema, args) in [
        (
            "https://json-schema.org/draft/2020-12/schema",
            &["export", "json:", "file.json"][..],
        ),
        ("https://example.com/schema", &["export", "file.json"]),
        (
            "https://json-schema.org/draft/custom",
            &["export", "file.json"],
        ),
    ] {
        let doc = serde_json::json!({"$schema":schema, "openapi":"3.0","x": 123});
        std::fs::write(cwd.join("file.json"), doc.to_string()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&success(run(cwd, args))).unwrap();
        assert_eq!(value, doc);
    }
}

#[test]
fn invalid_def_does_not_replace_an_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("data.json"), r#"{"key":13}"#).unwrap();
    std::fs::write(cwd.join("schema.cue"), "key: string").unwrap();
    std::fs::write(cwd.join("out.cue"), "unchanged").unwrap();
    assert!(
        !run(
            cwd,
            &["def", "schema.cue", "data.json", "-f", "-o", "out.cue"]
        )
        .status
        .success()
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("out.cue")).unwrap(),
        "unchanged"
    );
}

#[test]
fn standalone_inputs_default_to_current_language_without_overriding_modules() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("main.cue"),
        "package x\n#Schema: {a: int}\nrecord: {#Schema, a:1, extra:2}",
    )
    .unwrap();
    let args = ["export", "--language-version", "v0.17.0", "main.cue"];
    assert!(!run(cwd, &["export", "main.cue"]).status.success());
    success(run(cwd, &args));
    std::fs::create_dir(cwd.join("cue.mod")).unwrap();
    assert!(!run(cwd, &["export", "main.cue"]).status.success());
    success(run(cwd, &args));
    std::fs::write(
        cwd.join("cue.mod/module.cue"),
        "module: \"example.org/x\"\nlanguage: version: \"v0.18.0\"",
    )
    .unwrap();
    assert!(!run(cwd, &args).status.success());
    std::fs::write(
        cwd.join("cue.mod/module.cue"),
        "module: \"example.org/x\"\nlanguage: version: \"v0.17.0\"",
    )
    .unwrap();
    success(run(cwd, &["export", "main.cue"]));
}

#[test]
fn toml_and_binary_imports_round_trip_and_avoid_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("example.toml"),
        "title = 'sample'\n[app]\nports = [80, 443]\n",
    )
    .unwrap();
    success(run(cwd, &["import", "toml", "--dry-run", "example.toml"]));
    assert!(!cwd.join("example.cue").exists());
    success(run(cwd, &["import", "toml", "example.toml"]));
    let actual: serde_json::Value =
        serde_json::from_slice(&success(run(cwd, &["export", "example.cue"]))).unwrap();
    assert_eq!(
        actual,
        serde_json::json!({"title":"sample","app":{"ports":[80,443]}})
    );
    let data = [0, 255, 0x7f, b'\n', b'\\', b'\''];
    std::fs::write(cwd.join("bytes.bin"), data).unwrap();
    std::fs::write(cwd.join("bytes.cue"), "preserve: true").unwrap();
    success(run(cwd, &["import", "binary", "bytes.bin"]));
    assert_eq!(
        std::fs::read_to_string(cwd.join("bytes.cue")).unwrap(),
        "preserve: true"
    );
    success(run(cwd, &["import", "binary", "-f", "bytes.bin"]));
    assert_eq!(
        success(run(cwd, &["export", "--out", "binary", "bytes.cue"])),
        data
    );
}

#[test]
fn selectors_forced_by_a_root_validator_still_consume_each_record() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("main.cue"),
        r#"
        #S
        #S: matchIf({name!: _, ...}, {nested!: _, ...}, _) & {
            name?: string
            nested?: close({id?: string})
            ...
        }
    "#,
    )
    .unwrap();
    for (data, expected) in [
        (r#"{}"#, None),
        (r#"{"name":"ok","nested":{"id":"abc"}}"#, None),
        (r#"{"name":"bad"}"#, Some("nested")),
        (
            r#"{"name":"bad","nested":{"extra":false}}"#,
            Some("field not allowed"),
        ),
    ] {
        std::fs::write(cwd.join("data.jsonl"), format!("{{}}\n{data}\n")).unwrap();
        let out = run(cwd, &["vet", "-d", "#S", "main.cue", "data.jsonl"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), expected.is_none(), "{data} {error}");
        if let Some(needle) = expected {
            assert!(error.contains(needle), "{data} {error}");
        }
    }
}

#[test]
fn protobuf_enums_and_collections_round_trip_through_vet() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("user.proto"),
        r#"
        syntax = "proto3";
        package site;
        message User {
            optional string user_id = 1;
            repeated string groups = 2;
            map<string,int32> weights = 3;
            Status status = 4;
        }
        enum Status { UNKNOWN = 0; ACTIVE = 1; }
    "#,
    )
    .unwrap();
    success(run(
        cwd,
        &["import", "proto", "--proto_enum=json", "user.proto"],
    ));
    for (json, valid) in [
        (
            r#"{"userId":"u","groups":["admin"],"weights":{"a":2},"status":"ACTIVE"}"#,
            true,
        ),
        (r#"{"status":"MISSING"}"#, false),
        (r#"{"groups":[42]}"#, false),
        (r#"{"weights":{"a":"strong"}}"#, false),
    ] {
        std::fs::write(cwd.join("doc.json"), json).unwrap();
        let result = run(
            cwd,
            &["vet", "-d", "#User", "user_proto_gen.cue", "doc.json"],
        );
        assert_eq!(
            result.status.success(),
            valid,
            "{json}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn protobuf_conversion_checks_dependencies_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir(cwd.join("cue.mod")).unwrap();
    std::fs::write(
        cwd.join("cue.mod/module.cue"),
        "module: \"example.org/demo@v0\"\nlanguage: version: \"v0.18.0\"\n",
    )
    .unwrap();
    std::fs::write(cwd.join("user.proto"),"syntax=\"proto3\"; package demo; import \"data.proto\"; message User { data.Data value = 1; }").unwrap();
    for bad in [
        "syntax=\"proto3\"; package data; import \"user.proto\"; message Data {}",
        "syntax=\"proto3\"; package data; option go_package=\"../bad/path\"; message Data {}",
        "syntax=\"proto3\"; package data; message Other {}",
    ] {
        std::fs::write(cwd.join("data.proto"), bad).unwrap();
        assert!(
            !run(cwd, &["import", "proto", "user.proto"])
                .status
                .success(),
            "{bad}"
        );
        assert!(!cwd.join("user_proto_gen.cue").exists());
        assert!(!cwd.join("cue.mod/gen").exists());
    }
    std::fs::write(
        cwd.join("data.proto"),
        "syntax=\"proto3\"; package data; message Data { int32 count=1; }",
    )
    .unwrap();
    success(run(cwd, &["import", "proto", "--dry-run", "user.proto"]));
    assert!(!cwd.join("cue.mod/gen").exists());
    success(run(cwd, &["import", "proto", "user.proto"]));
    let generated = cwd.join("cue.mod/gen/googleapis.com/data/data_proto_gen.cue");
    std::fs::write(&generated, "// edited").unwrap();
    success(run(cwd, &["import", "proto", "-f", "user.proto"]));
    assert_eq!(std::fs::read_to_string(&generated).unwrap(), "// edited");
    success(run(cwd, &["import", "proto", "-Rf", "user.proto"]));
    assert!(
        std::fs::read_to_string(&generated)
            .unwrap()
            .contains("count?: int32")
    );
}

#[test]
fn legacy_embedding_opens_only_the_literal_with_an_ellipsis() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir(cwd.join("cue.mod")).unwrap();
    std::fs::write(
        cwd.join("cue.mod/module.cue"),
        "module: \"example.org/legacy\"\nlanguage: version: \"v0.15.0\"\n",
    )
    .unwrap();
    std::fs::write(cwd.join("data.json"), r#"{"kind":"test","extra":2}"#).unwrap();
    let schema = cwd.join("defs.cue");
    let vet = || run(cwd, &["vet", "-d", "#Object", "defs.cue", "data.json"]);
    std::fs::write(&schema, "#Base: kind: string\n#Object: {#Base, ...}\n").unwrap();
    success(vet());
    std::fs::write(&schema, "#Base: kind: string\n#Object: {#Base} & {...}\n").unwrap();
    assert!(!vet().status.success());
    std::fs::write(&schema, "#Base: kind: string\n#Object: {#Base..., ...}\n").unwrap();
    assert!(!vet().status.success());
    std::fs::write(
        &schema,
        "@experiment(explicitopen)\n#Base: kind: string\n#Object: {#Base..., ...}\n",
    )
    .unwrap();
    success(vet());
}

#[test]
fn vet_reports_the_original_selected_value_and_json_field() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("a.cue"),
        "package demo\nself: \"expected\"\n#Data: name: string\n",
    )
    .unwrap();
    std::fs::write(cwd.join("in.json"), "\"other\"\n").unwrap();
    let result = run(cwd, &["vet", "-d", "self", "a.cue", "in.json"]);
    assert!(!result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&result.stderr),
        "conflicting values \"expected\" and \"other\":\n    ./a.cue:2:7\n    ./in.json:1:1\n"
    );
    std::fs::write(
        cwd.join("in.json"),
        "{\n  \"name\":\"x\",\n  \"bad\":true\n}\n",
    )
    .unwrap();
    let result = run(cwd, &["vet", "-d", "#Data", "a.cue", "in.json"]);
    assert!(!result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&result.stderr),
        "bad: field not allowed:\n    ./in.json:3:4\n"
    );
}

#[test]
fn list_arithmetic_is_deferred_only_for_incomplete_elements() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let source = cwd.join("array.cue");
    for expr in ["3 * [int]", "[int] * 3", "[int] + [1]", "2 * [{n: string}]"] {
        std::fs::write(&source, format!("#Array: {expr}\n")).unwrap();
        success(run(cwd, &["vet", "-c=false", "array.cue"]));
        assert!(
            !run(cwd, &["export", "-e", "#Array", "array.cue"])
                .status
                .success()
        );
    }
    for (expr, replacement) in [("2 * [1]", "list.Repeat"), ("[1] + [2]", "list.Concat")] {
        std::fs::write(&source, format!("array: {expr}\n")).unwrap();
        let out = run(cwd, &["vet", "-c=false", "array.cue"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(replacement));
    }
}

#[test]
fn vet_distinguishes_missing_fields_in_open_and_closed_values() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for (source, open) in [
        ("a: {}\nx: a.b", true),
        ("a: {...}\nx: a.b", true),
        ("a: close({})\nx: a.b", false),
        ("#A: {}\nx: #A.b", false),
    ] {
        std::fs::write(cwd.join("config.cue"), source).unwrap();
        let result = run(cwd, &["vet", "-c=false", "config.cue"]);
        assert_eq!(
            result.status.success(),
            open,
            "{source}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!run(cwd, &["export", "config.cue"]).status.success());
    }
}

#[test]
fn errors_from_failed_alternatives_keep_their_relative_paths() {
    let dir = tempfile::tempdir().unwrap();
    for (source, expected) in [
        (
            r#"item: ({name: "a"} | {name: "b"}) & {name: "other"}"#,
            "item.name: conflicting values",
        ),
        (
            r#"item: ({rows: [{"full.name": "a"}]} | {rows: [{"full.name": "b"}]}) & {rows: [{"full.name": "other"}]}"#,
            r#"item.rows[0]."full.name": conflicting values"#,
        ),
        ("item: ([1] | [2]) & [4]", "item[0]: conflicting values"),
        (r#"item: error("foo: hello")"#, "item: foo: hello"),
    ] {
        std::fs::write(dir.path().join("input.cue"), source).unwrap();
        for cmd in ["export", "vet", "eval"] {
            let output = run(dir.path(), &[cmd, "input.cue"]);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success());
            assert!(stderr.contains(expected), "{cmd} {source}\n{stderr}");
        }
    }
}

#[test]
fn toml_documents_are_interchangeable_between_the_cli_and_builtins() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let source = r#"
import "encoding/toml"
data: {
    message: "hello"
    byteString: '\x00\xff'
    servers: [{name: "alpha", ports:[80,443]}, {name:"beta"}]
    ignored?: string
    _internal: true
    empty: null
    "dotted.key": {value: "O'Reilly"}
}
encoded: toml.Marshal(data)
decoded: toml.Unmarshal(encoded)
"#;
    std::fs::write(cwd.join("data.cue"), source).unwrap();
    let bytes = success(run(
        cwd,
        &["export", "--out", "toml", "-e", "data", "data.cue"],
    ));
    assert_eq!(
        bytes,
        success(run(
            cwd,
            &["export", "--out", "binary", "-e", "encoded", "data.cue"]
        ))
    );
    let decode = |args: &[&str]| -> serde_json::Value {
        serde_json::from_slice(&success(run(cwd, args))).unwrap()
    };
    std::fs::write(cwd.join("config.toml"), &bytes).unwrap();
    let expected = serde_json::json!({
        "message":"hello","byteString":[0,255],
        "servers":[{"name":"alpha","ports":[80,443]}, {"name":"beta"}],
        "dotted.key":{"value":"O'Reilly"}
    });
    assert_eq!(decode(&["export", "config.toml"]), expected);
    assert_eq!(decode(&["export", "data.cue", "-e", "decoded"]), expected);
    std::fs::write(cwd.join("raw"), &bytes).unwrap();
    assert_eq!(decode(&["export", "toml:", "raw"]), expected);
    std::fs::write(
        cwd.join("schema.cue"),
        "message: string\nservers: [...{name: string}]",
    )
    .unwrap();
    success(run(cwd, &["vet", "schema.cue", "config.toml"]));
    std::fs::write(cwd.join("config.toml"), "message = 12\n").unwrap();
    assert!(
        !run(cwd, &["vet", "schema.cue", "config.toml"])
            .status
            .success()
    );
    for malformed in ["k = 1\nk = 2\n", "bad = [", "bad = nan"] {
        std::fs::write(cwd.join("bad.toml"), malformed).unwrap();
        assert!(!run(cwd, &["export", "bad.toml"]).status.success());
    }
    for unsupported in ["[1, 2]", "x: [null]", "x: int", "x!: string"] {
        std::fs::write(cwd.join("invalid.cue"), unsupported).unwrap();
        assert!(
            !run(cwd, &["export", "invalid.cue", "--out", "toml"])
                .status
                .success(),
            "{unsupported}"
        );
    }
}

#[test]
fn auto_and_data_imports_discover_toml_tables_in_directories() {
    for mode in ["auto", "data"] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("app.toml"), "[server]\nport = 8080\n").unwrap();
        std::fs::write(cwd.join("skip.txt"), "hello").unwrap();
        success(run(cwd, &["import", mode, "."]));
        assert!(!cwd.join("skip.cue").exists());
        let data = success(run(cwd, &["export", "app.cue"]));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
            serde_json::json!({"server":{"port":8080}})
        );
    }
}

#[test]
fn openapi_preserves_recursive_references_and_rejects_unbounded_expansion() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let source = r#"import "encoding/openapi"
config: openapi.#Config & {version: "3.0.0"}
schema: {
    // A recursive tree.
    #Node: {
        value: int
        children?: [...#Node]
    }
}
result: openapi.MarshalSchema(config, schema)
"#;
    let file = cwd.join("schema.cue");
    std::fs::write(&file, source).unwrap();
    let args = ["export", "-e", "result", "schema.cue", "--out", "text"];
    let data = success(run(cwd, &args));
    let doc: serde_json::Value = serde_json::from_slice(&data).unwrap();
    let schemas = &doc["components"]["schemas"];
    assert_eq!(schemas["Node"]["description"], "A recursive tree.");
    assert_eq!(schemas["Node"]["required"], serde_json::json!(["value"]));
    assert_eq!(
        schemas["Node"]["properties"]["children"]["items"]["$ref"],
        "#/components/schemas/schema.Node"
    );
    assert_eq!(schemas["Node"], schemas["schema.Node"]);
    std::fs::write(
        &file,
        source.replace("config, schema", "config & {expandReferences:true}, schema"),
    )
    .unwrap();
    let output = run(cwd, &args);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cyclic reference"),
        "{output:?}"
    );
    for malformed in [
        source.replace("3.0.0", "unsupported"),
        source.replace("version: \"3.0.0\"", "version: \"3.0.0\", bad: true"),
        source.replace("value: int", "value: #Missing"),
        source.replace("value: int", "value: string & len(_) > 0"),
    ] {
        std::fs::write(&file, malformed).unwrap();
        assert!(!run(cwd, &args).status.success());
    }
}

#[test]
fn vet_maps_all_selected_record_errors_without_rereading_input() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("a.cue"),
        "package demo\nself: \"expected\"\n#Data: name: string\n",
    )
    .unwrap();
    std::fs::write(cwd.join("one.json"), "\"other\"\n").unwrap();
    std::fs::write(cwd.join("two.json"), "\"again\"\n").unwrap();
    std::fs::write(cwd.join("keys.json"), "{\"name\":\"x\",\"bad\": 1}\n").unwrap();
    std::fs::write(cwd.join("keys.yaml"), "name: \"x\"\n\"bad\": 1\n").unwrap();
    for flags in [&["vet"][..], &["vet", "-E"][..]] {
        for (inputs, expected) in [
            (
                ["-d", "self", "a.cue", "one.json", "two.json"],
                "\
conflicting values \"expected\" and \"other\":
    ./a.cue:2:7
    ./one.json:1:1
conflicting values \"expected\" and \"again\":
    ./a.cue:2:7
    ./two.json:1:1
",
            ),
            (
                ["-d", "#Data", "a.cue", "keys.json", "keys.yaml"],
                "\
bad: field not allowed:
    ./keys.json:1:14
bad: field not allowed:
    ./keys.yaml:2:1
",
            ),
        ] {
            let out = run(cwd, &[flags, &inputs].concat());
            assert!(!out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stderr), expected);
        }
    }
}

#[test]
fn json_schema_type_errors_keep_siblings_and_quoted_label_positions() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("nestedschema.json"),
        r#"{"properties":{"a.b":{"type":"object","properties":{"v":{"type":"integer"}}},"age":{"type":"integer"}},"type":"object"}"#).unwrap();
    std::fs::write(
        cwd.join("nested.json"),
        r#"{"a.b":{"v": "bad"},"age":"bad"}"#,
    )
    .unwrap();
    for cmd in ["vet", "export"] {
        let out = run(
            cwd,
            &[cmd, "nested.json", "jsonschema:", "nestedschema.json"],
        );
        assert!(!out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "\
\"a.b\".v: conflicting values \"bad\" and int (mismatched types string and int):
    ./nested.json:1:14
    ./nestedschema.json:1:59
age: conflicting values \"bad\" and int (mismatched types string and int):
    ./nested.json:1:27
    ./nestedschema.json:1:86
"
        );
    }
}

#[test]
fn definitions_inline_data_and_preserve_constraints_without_input_files() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir(cwd.join("cue.mod")).unwrap();
    std::fs::write(
        cwd.join("cue.mod/module.cue"),
        "module: \"example.com/project@v0\"\nlanguage: version: \"v0.18.0\"\n",
    )
    .unwrap();
    std::fs::write(
        cwd.join("source.cue"),
        r#"@extern(embed)
package example
msg: string @embed(file=message.txt) @other(flag)
config: _ @embed(file=one.json) @embed(file=two.json)
data: {
    @embed(file=two.json)
    @other(data)
    child: _ @embed(file=one.json)
}
#Type: {id: int}
"#,
    )
    .unwrap();
    std::fs::write(cwd.join("one.json"), r#"{"id":4}"#).unwrap();
    std::fs::write(cwd.join("two.json"), r#"{"title":"Demo"}"#).unwrap();
    std::fs::write(cwd.join("message.txt"), "hello").unwrap();
    let expected = success(run(cwd, &["export", "source.cue"]));
    let generated = String::from_utf8(success(run(cwd, &["def", "source.cue"]))).unwrap();
    for part in ["string", "@other(flag)", "@other(data)", "#Type", "int"] {
        assert!(generated.contains(part), "missing {part}: {generated}");
    }
    assert!(!generated.contains("@embed"), "{generated}");
    let standalone = tempfile::tempdir().unwrap();
    std::fs::write(standalone.path().join("def.cue"), &generated).unwrap();
    let as_json = |data: &[u8]| serde_json::from_slice::<serde_json::Value>(data).unwrap();
    assert_eq!(
        as_json(&success(run(standalone.path(), &["export", "def.cue"]))),
        as_json(&expected),
        "{generated}"
    );
}

#[test]
fn cue_output_preserves_leading_comments_on_their_fields_only_for_export() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("doc.cue"),
        r#"package example
// A value
a: 1
longer: 2
// The group
group: {
    // Nested
    x: 2
}
// Shorthand
last: child: 3
// Second description
a: 1
"#,
    )
    .unwrap();
    let export = |args: &[&str]| String::from_utf8(success(run(cwd, args))).unwrap();
    let output = export(&["export", "--out", "cue", "doc.cue"]);
    assert_eq!(
        output,
        "// A value\n//\n// Second description\na:      1\nlonger: 2\n// The group\ngroup: {\n\t// Nested\n\tx: 2\n}\nlast: {\n\t// Shorthand\n\tchild: 3\n}\n"
    );
    assert_eq!(
        export(&["export", "--out", "cue", "-e", "group", "doc.cue"]),
        "// Nested\nx: 2\n"
    );
    assert!(!export(&["eval", "doc.cue"]).contains("//"));
    assert!(!export(&["export", "doc.cue"]).contains("//"));
}

#[test]
fn cue_export_groups_local_comments_before_unique_inherited_comments() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(
        cwd.join("doc.cue"),
        r#"package example
#S: {
    // Shared
    x: int
}
v: #S & {
    // Local
    x: 1
    // Local
    x: 1
}
"#,
    )
    .unwrap();
    assert_eq!(
        success(run(cwd, &["export", "--out", "cue", "doc.cue"])),
        b"v: {\n\t// Local\n\t//\n\t// Shared\n\tx: 1\n}\n"
    );
}

#[test]
fn mixed_definitions_retain_the_original_schema_reference() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("cue.mod")).unwrap();
    std::fs::create_dir(dir.join("widget")).unwrap();
    std::fs::write(
        dir.join("cue.mod/module.cue"),
        "module: \"example.org/shop@v0\"\nlanguage: version: \"v0.18.0\"\n",
    )
    .unwrap();
    let schema = dir.join("widget/schema.cue");
    let update = |version: u8| {
        std::fs::write(
            &schema,
            format!("package widget\n#Widget: {{model: string, revision: {version}}}\n"),
        )
        .unwrap()
    };
    update(1);
    std::fs::write(
        dir.join("input.cue"),
        r#"package shop
import api "example.org/shop/widget"
w: api.#Widget
"#,
    )
    .unwrap();
    std::fs::write(dir.join("record.json"), r#"{"w":{"model":"radio"}}"#).unwrap();
    for selected in [false, true] {
        update(1);
        let mut args = vec!["def", "input.cue", "record.json"];
        if selected {
            args.extend(["-e", "w"]);
        }
        let text = String::from_utf8(success(run(dir, &args))).unwrap();
        assert!(
            text.contains("import api \"example.org/shop/widget\""),
            "{text}"
        );
        assert!(text.contains("api.#Widget & {model: \"radio\"}"), "{text}");
        assert!(!text.contains("revision:"), "{text}");
        std::fs::write(dir.join("generated.cue"), &text).unwrap();
        update(2);
        let out = success(run(dir, &["export", "generated.cue"]));
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let widget = if selected { &json } else { &json["w"] };
        assert_eq!(widget["revision"], 2, "{text}");
        assert_eq!(widget["model"], "radio", "{text}");
        let other = if selected {
            r#"{"model":3}"#
        } else {
            r#"{"w":{"model":3}}"#
        };
        std::fs::write(dir.join("bad.json"), other).unwrap();
        assert!(
            !run(dir, &["vet", "generated.cue", "bad.json"])
                .status
                .success()
        );
    }
    std::fs::write(
        dir.join("local.cue"),
        "#Widget: {model: string}\nw: #Widget\n",
    )
    .unwrap();
    let text = String::from_utf8(success(run(dir, &["def", "local.cue", "record.json"]))).unwrap();
    assert!(text.contains("w: #Widget & {model: \"radio\"}"), "{text}");
}

#[test]
fn mixed_definitions_keep_all_constraints_when_a_field_is_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("data.json"), r#"{"w":{"model":"radio"}}"#).unwrap();
    std::fs::write(
        cwd.join("schema.cue"),
        r#"#W: {model: string, port: int}
w: #W
w: {port: 80} | {port: 81}
"#,
    )
    .unwrap();
    let text = String::from_utf8(success(run(cwd, &["def", "schema.cue", "data.json"]))).unwrap();
    assert!(text.contains("w: #W &"), "{text}");
    std::fs::write(cwd.join("out.cue"), &text).unwrap();
    for (port, valid) in [(80, true), (81, true), (82, false)] {
        std::fs::write(cwd.join("port.cue"), format!("w: port: {port}")).unwrap();
        let output = run(cwd, &["export", "out.cue", "port.cue"]);
        assert_eq!(
            output.status.success(),
            valid,
            "{text} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if valid {
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(json["w"]["model"], "radio", "{text}");
        }
    }
}
