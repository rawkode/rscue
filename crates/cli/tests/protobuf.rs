//! Wire representations are selected by the input and output qualifiers.
//! The same CUE schema must continue to reject wrongly typed plain data.
use serde_json::{Value, json};
use std::fs;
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
fn output(dir: &Path, args: &[&str]) -> Value {
    let data = run(dir, args);
    assert!(
        data.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&data.stderr)
    );
    serde_json::from_slice(&data.stdout).unwrap()
}

#[test]
fn protobuf_inputs_use_the_actual_schema_for_each_field() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("config.cue"),
        r#"
        #Record: {
            id: uint64
            items: [...{n: int & >=1, blob: bytes}]
            keys: {
                [=~"^a"]: bytes
                [=~"^b"]: int
                [=~"^c"]: string
            }
            mode: *5 | int
            other: int | string
            missing: null | int
        }
    "#,
    )
    .unwrap();
    fs::write(
        cwd.join("config.json"),
        r#"{
        "id":"18446744073709551615",
        "items":[{"n":"2","blob":"_w"},{"n":"3","blob":"YQ=="}],
        "keys":{"a1":"WA","b1":"42","c1":"42"},
        "mode":null,"other":"5","missing":null
    }"#,
    )
    .unwrap();
    let expected = json!({
        "id":u64::MAX,
        "items":[{"n":2,"blob":"/w=="},{"n":3,"blob":"YQ=="}],
        "keys":{"a1":"WA==","b1":42,"c1":"42"},
        "mode":5,"other":"5","missing":null
    });
    for qualifier in ["pb:", "json+pb:", "pb+json:"] {
        let args = [
            "export",
            "-d",
            "#Record",
            "config.cue",
            qualifier,
            "config.json",
        ];
        assert_eq!(output(cwd, &args), expected);
    }
    for command in ["eval", "export", "vet"] {
        let plain = run(
            cwd,
            &[command, "-d", "#Record", "config.cue", "config.json"],
        );
        assert!(!plain.status.success(), "{command} {plain:?}");
    }
}

#[test]
fn protobuf_preserves_enumeration_metadata_and_field_presence() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("types.cue"),
        r#"
        value: {"RED", #enumValue: 1} | {"BLUE", #enumValue: 2}
        normal: string
        count?: int
    "#,
    )
    .unwrap();
    fs::write(cwd.join("ok.json"), r#"{"value":2,"normal":"2"}"#).unwrap();
    assert_eq!(
        output(cwd, &["export", "types.cue", "pb:ok.json"]),
        json!({"value":"BLUE","normal":"2"})
    );
    fs::write(cwd.join("bad.json"), r#"{"value":3,"normal":"2"}"#).unwrap();
    let err = run(cwd, &["export", "types.cue", "pb:bad.json"]);
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(!err.status.success());
    assert!(
        stderr.contains("could not locate integer enum value 3")
            && stderr.contains("./bad.json:1:10"),
        "{stderr}"
    );
    fs::write(
        cwd.join("optional.json"),
        r#"{"value":1,"normal":"2","count":"2"}"#,
    )
    .unwrap();
    assert!(
        !run(cwd, &["vet", "types.cue", "pb:optional.json"])
            .status
            .success()
    );
    assert!(!run(cwd, &["export", "pb:ok.json"]).status.success());
}

#[test]
fn only_annotated_64_bit_fields_are_quoted_at_the_wire_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("msg.cue"),
        r#"
        #Item: {
            large: 42 @protobuf(1,uint64)
            small: 42 @protobuf(2,int32)
        }
        root: #Item
        repeated: [#Item,#Item]
        ordinary: 42
        annotated: 9 @protobuf(3,fixed64)
    "#,
    )
    .unwrap();
    let item = json!({"large":"42","small":42});
    let expected = json!({"root":item,"repeated":[item,item],"ordinary":42,"annotated":"9"});
    for cmd in ["eval", "export", "def"] {
        assert_eq!(output(cwd, &[cmd, "msg.cue", "--out", "json+pb"]), expected);
    }
    let compact = run(cwd, &["export", "msg.cue", "-o", "pb+json+compact:-"]);
    assert!(compact.status.success());
    assert!(!compact.stdout.contains(&b' '));
    assert_eq!(
        serde_json::from_slice::<Value>(&compact.stdout).unwrap(),
        expected
    );
    let json = output(cwd, &["export", "msg.cue"]);
    assert_eq!(json["root"]["large"], 42);
    assert_eq!(json["annotated"], 9);
    let result = run(cwd, &["export", "msg.cue", "--out", "pb"]);
    assert!(!result.status.success());
}

#[test]
fn repeated_records_follow_the_tail_type_and_specialize_dynamic_keys() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("schema.cue"),
        r#"
        items: [...{
            n: int
            payload: {
                [=~"^a"]: bytes
                [=~"^b"]: int
                [=~"^c"]: string
            }
        }]
    "#,
    )
    .unwrap();
    let rows = [
        r#"{"n":"1","payload":{"a":"YQ","b":"42"}}"#,
        r#"{"n":"2","payload":{"a":"Yg","b":"43"}}"#,
        r#"{"n":"3","payload":{"b":"44","c":"45"}}"#,
        r#"{"n":"4","payload":{"a":"Yw","b":"46"}}"#,
    ];
    let expected = json!({"items":[
        {"n":1,"payload":{"a":"YQ==","b":42}},
        {"n":2,"payload":{"a":"Yg==","b":43}},
        {"n":3,"payload":{"b":44,"c":"45"}},
        {"n":4,"payload":{"a":"Yw==","b":46}}
    ]});
    for (file, delimiter) in [("stream.jsonl", "\n"), ("stream.yaml", "\n---\n")] {
        fs::write(cwd.join(file), rows.join(delimiter)).unwrap();
        let args = [
            "export",
            "--list",
            "-l",
            r#""items""#,
            "schema.cue",
            "pb:",
            file,
        ];
        assert_eq!(output(cwd, &args), expected, "{file}");
    }
    fs::write(cwd.join("tuple.cue"), "[{n:int},{n:int},{n:int},{n:int}]\n").unwrap();
    // --list uses the open element. A tuple has no shared element type.
    assert!(
        !run(
            cwd,
            &["export", "--list", "tuple.cue", "pb:", "stream.jsonl"]
        )
        .status
        .success()
    );
}

#[test]
fn only_definitions_referenced_as_alternatives_are_enum_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("choices.cue"),
        r#"
        #red: 1
        #blue: 2
        #unrelated: 2
        #Color: #red | #blue
        color: #Color
        numbers: [string]: #red | #blue
        colors: [...#Color]
        "#,
    )
    .unwrap();
    fs::write(
        cwd.join("valid.json"),
        r#"{"color":"blue","numbers":{"a":"red","b":"blue"},"colors":["red","2"]}"#,
    )
    .unwrap();
    assert_eq!(
        output(cwd, &["export", "choices.cue", "pb:", "valid.json"]),
        json!({"color":2,"numbers":{"a":1,"b":2},"colors":[1,2]})
    );
    fs::write(
        cwd.join("invalid.json"),
        r#"{"color":"unrelated","numbers":{},"colors":[]}"#,
    )
    .unwrap();
    assert!(
        !run(cwd, &["export", "choices.cue", "pb:", "invalid.json"])
            .status
            .success()
    );
}

#[test]
fn integer_enum_ids_require_a_direct_choice_and_a_signed_64_bit_index() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for (schema, index, message) in [
        (
            r#"#Enum: {"one",#enumValue:1} | {"two",#enumValue:2}
x:#Enum"#,
            "1",
            "could not locate integer enum value 1",
        ),
        (
            r#"x: {"one", #enumValue: 9223372036854775808}"#,
            "9223372036854775808",
            "invalid enum index",
        ),
        (r#"x: {"red", #enumValue: -1}"#, "-1", "conflicting values"),
    ] {
        fs::write(cwd.join("message.cue"), schema).unwrap();
        fs::write(cwd.join("message.json"), format!(r#"{{"x":{index}}}"#)).unwrap();
        let err = run(cwd, &["export", "message.cue", "pb:", "message.json"]);
        assert!(!err.status.success());
        let err = String::from_utf8_lossy(&err.stderr);
        assert!(err.contains(message), "{schema} {err}");
    }
}
