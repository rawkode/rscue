//! End-to-end schema conversion, independent of formatting and key order.
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rscue"))
        .current_dir(cwd)
        .env("CUE_REGISTRY", "none")
        .args(args)
        .output()
        .unwrap()
}
fn schema(cwd: &Path, args: &[&str]) -> Value {
    let output = run(cwd, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn selections_keep_transitive_components_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("a.cue"),
        "package test\n#Int: int\n#Unused: string",
    )
    .unwrap();
    fs::write(cwd.join("b.cue"), "package test\n#Test: value: #Int").unwrap();
    fs::write(cwd.join("data.json"), "{}").unwrap();
    for command in ["eval", "export", "def"] {
        let output = schema(
            cwd,
            &[
                command,
                "a.cue",
                "b.cue",
                "data.json",
                "-e",
                "{#Output: #Test}",
                "-o",
                "openapi:-",
            ],
        );
        let schemas = &output["components"]["schemas"];
        assert_eq!(schemas.as_object().unwrap().len(), 3, "{output}");
        assert_eq!(schemas["Output"]["$ref"], "#/components/schemas/Test");
        assert_eq!(
            schemas["Test"]["properties"]["value"]["$ref"],
            "#/components/schemas/Int"
        );
        assert_eq!(schemas["Int"], json!({"type":"integer"}));
        let shape = schema(
            cwd,
            &[
                command,
                "a.cue",
                "b.cue",
                "data.json",
                "-e",
                "#Test",
                "--out",
                "jsonschema",
            ],
        );
        assert_eq!(shape["$defs"], json!({"Int":{"type":"integer"}}));
        assert_eq!(shape["additionalProperties"], false);
        assert_eq!(shape["properties"]["value"]["$ref"], "#/$defs/Int");
    }
}

#[test]
fn json_schema_names_distinguish_scopes_and_preserve_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("doc.cue"),
        r#"
        #Node:{value:int,next?:#Node}
        #Ignored:bytes
        node:#Node
        a:{x:1,y:x}
        b:{x:2,y:x}
    "#,
    )
    .unwrap();
    let output = schema(cwd, &["def", "--out", "jsonschema", "doc.cue"]);
    assert_eq!(
        output["$defs"]["Node"]["properties"]["next"]["$ref"],
        "#/$defs/Node"
    );
    assert_eq!(output["$defs"]["Node"]["additionalProperties"], false);
    assert_eq!(output["required"], json!(["node"]));
    assert_eq!(output["$defs"].as_object().unwrap().len(), 3);
    for (label, n) in [("a", 1), ("b", 2)] {
        let pointer = output["properties"][label]["properties"]["y"]["$ref"]
            .as_str()
            .unwrap();
        assert_eq!(pointer, format!("#/$defs/{label}.x"));
        assert_eq!(output.pointer(&pointer[1..]).unwrap(), &json!({"const":n}));
    }
}

#[test]
fn supplied_fields_are_optional_in_the_generated_schema_but_bang_stays_required() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("doc.cue"),
        r#"
        #Config:{
          count: int & >=2
          label: *"dev"|string
          a:1
          b:a+1
          must!:true
          opt?:bool
          open:{nested:int,...}
          ...
        }
    "#,
    )
    .unwrap();
    let shape = schema(
        cwd,
        &[
            "export",
            "--out",
            "jsonschema+json+compact",
            "doc.cue",
            "-e",
            "#Config",
        ],
    );
    assert_eq!(shape["additionalProperties"], true);
    assert_eq!(shape["required"], json!(["count", "must", "open"]));
    let props = &shape["properties"];
    assert_eq!(props["label"], json!({"type":"string"}));
    assert_eq!(props["count"], json!({"type":"integer","minimum":2}));
    assert_eq!(props["b"], json!({"const":2}));
    assert_eq!(props["open"]["additionalProperties"], true);
    assert_eq!(props["open"]["required"], json!(["nested"]));
}

#[test]
fn schema_qualifiers_share_encoding_and_output_protection() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("doc.cue"), "#Test: {x: int}").unwrap();
    for cmd in ["def", "eval", "export"] {
        let a = run(cwd, &[cmd, "--out", "openapi+yaml", "doc.cue"]);
        let b = run(cwd, &[cmd, "-o", "yaml+openapi:-", "doc.cue"]);
        assert!(a.status.success() && b.status.success());
        assert_eq!(a.stdout, b.stdout);
        assert!(a.stdout.starts_with(b"openapi: 3.0.0\n"));
        for tag in [
            "jsonschema+openapi",
            "openapi+bad",
            "jsonschema+data",
            "jsonschema+compact",
        ] {
            assert!(
                !run(cwd, &[cmd, "--out", tag, "doc.cue"]).status.success(),
                "{cmd} {tag}"
            );
        }
        fs::write(cwd.join("out.json"), "original").unwrap();
        assert!(
            !run(cwd, &[cmd, "doc.cue", "-o", "jsonschema:out.json"])
                .status
                .success()
        );
        assert_eq!(
            fs::read_to_string(cwd.join("out.json")).unwrap(),
            "original"
        );
    }
}

#[test]
fn json_pointers_escape_colliding_names_and_decode_uri_fragments() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("in.cue"),
        "#a: {v: string}\na: 1\nb: a\nx: #a\nother: _",
    )
    .unwrap();
    let output = schema(cwd, &["def", "--out", "jsonschema", "in.cue"]);
    assert_eq!(output["properties"]["x"]["$ref"], "#/$defs/%23a");
    assert_eq!(output["properties"]["b"]["$ref"], "#/$defs/a");
    assert_eq!(output["properties"]["other"], true);
    assert_eq!(output["$defs"]["#a"]["properties"]["v"]["type"], "string");
    fs::write(cwd.join("generated.json"), output.to_string()).unwrap();
    let decoded = run(cwd, &["def", "jsonschema:", "generated.json"]);
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let source = String::from_utf8(decoded.stdout).unwrap();
    assert!(source.contains(r##"#Definitions["#a"]"##), "{source}");
    assert!(!source.contains("%23a"));
    fs::write(cwd.join("converted.cue"), &source).unwrap();
    let check = run(cwd, &["vet", "-c=false", "converted.cue"]);
    assert!(
        check.status.success(),
        "{source}\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn openapi_preserves_lexical_references_and_the_selected_document_root() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("in.cue"),
        r#"
        #Unused: string
        #Val: {a: 1, b: a, inner: {a: "x", b: a}, next?: #Val}
        wrapper: #Val
        scalar: wrapper.a
        nested: {#Doc: #Val}
    "#,
    )
    .unwrap();
    for choice in ["{#Doc: #Val}", "nested"] {
        let result = schema(cwd, &["def", "in.cue", "--out", "openapi", "-e", choice]);
        let components = &result["components"]["schemas"];
        assert_eq!(
            components["Doc"]["$ref"], "#/components/schemas/Val",
            "{result}"
        );
        assert!(components.get("Unused").is_none());
        assert_eq!(
            components["Val"]["properties"]["next"]["$ref"],
            "#/components/schemas/Val"
        );
        assert_eq!(
            components["Val"]["properties"]["b"]["$ref"],
            "#/components/schemas/Val.a"
        );
        assert_eq!(components["Val.a"]["enum"], json!([1]));
        assert_eq!(
            components["Val"]["properties"]["inner"]["properties"]["b"]["$ref"],
            "#/components/schemas/Val.inner.a"
        );
        assert_eq!(components["Val.inner.a"]["enum"], json!(["x"]));
    }
    for choice in ["scalar", "wrapper.a"] {
        let document = schema(cwd, &["def", "--out", "openapi", "-e", choice, "in.cue"]);
        assert_eq!(document["components"]["schemas"], json!({}));
    }
    let invalid = run(cwd, &["def", "--out", "openapi", "-e", "wrapper", "in.cue"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("unsupported top-level field"));
}

#[test]
fn schema_pattern_fields_use_the_document_scope() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("in.cue"), r#"[=~"^x-"]: int"#).unwrap();
    let output = schema(cwd, &["def", "--out", "jsonschema", "in.cue"]);
    assert_eq!(
        output["patternProperties"]["^x-"],
        json!({"type":"integer"})
    );
    let output = schema(cwd, &["def", "--out", "openapi", "in.cue"]);
    assert_eq!(output["components"]["schemas"], json!({}));
}

#[test]
fn schema_projection_combines_closed_fields_and_skips_unrelated_computations() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(
        cwd.join("one.cue"),
        r#"package app
        #Record: {name: string}
        a: #Record
        other: int
        unsupported: other + 1
    "#,
    )
    .unwrap();
    fs::write(
        cwd.join("two.cue"),
        r#"package app
        #Record: {port: int, name: =~"^api"}
        b: a
        sums: {n:1, v: n+1}
    "#,
    )
    .unwrap();
    let generate = |selector: &str| {
        schema(
            cwd,
            &[
                "def",
                "one.cue",
                "two.cue",
                "--out",
                "jsonschema",
                "-e",
                selector,
            ],
        )
    };
    let shape = generate("#Record");
    assert_eq!(shape["additionalProperties"], false);
    assert_eq!(shape["required"], json!(["name", "port"]));
    assert_eq!(shape["properties"]["port"], json!({"type":"integer"}));
    assert_eq!(
        shape["properties"]["name"],
        json!({"type":"string", "pattern":"^api"})
    );
    assert!(shape.get("allOf").is_none());
    assert_eq!(generate("b.port")["type"], "integer");
    assert_eq!(generate("sums.v")["const"], 2);
    let selected = schema(
        cwd,
        &[
            "def",
            "one.cue",
            "two.cue",
            "--out",
            "openapi",
            "-e",
            "{#Output: b.port}",
        ],
    );
    assert_eq!(
        selected["components"]["schemas"]["Output"]["$ref"],
        "#/components/schemas/b.port"
    );
    assert_eq!(
        selected["components"]["schemas"]["b.port"]["type"],
        "integer"
    );
    let dynamic = run(
        cwd,
        &[
            "def",
            "one.cue",
            "two.cue",
            "--out",
            "jsonschema",
            "-e",
            "unsupported",
        ],
    );
    assert!(
        !dynamic.status.success(),
        "a computation over future data has no fixed scalar"
    );
}
