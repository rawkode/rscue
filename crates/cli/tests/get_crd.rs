use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn resource(group: &str, scope: &str) -> Value {
    json!({
        "apiVersion": "apiextensions.k8s.io/v1",
        "kind": "CustomResourceDefinition",
        "spec": {
            "group": group,
            "scope": scope,
            "names": {"kind": "Widget", "singular": "widget", "plural": "widgets"},
            "versions": [{
                "name":"v1",
                "schema": {"openAPIV3Schema": {
                    "type": "object",
                    "required": ["spec"],
                    "properties": {
                        "spec": {
                            "type": "object",
                            "required": ["port"],
                            "properties": {
                                "port": {"x-kubernetes-int-or-string":true, "anyOf":[{"type":"integer"},{"type":"string"}]},
                                "when": {"type":"string","format":"date-time"},
                                "options": {"type":"object","x-kubernetes-preserve-unknown-fields":true},
                                "replicas": {"type":"integer","minimum":1}
                            }
                        }
                    }
                }}
            }]
        }
    })
}

fn run(dir: &Path, args: &[&str], input: &Value) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rscue"))
        .args(args)
        .current_dir(dir)
        .env("CUE_REGISTRY", "none")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn generate(dir: &Path, input: &Value) -> Output {
    run(dir, &["get", "crd", "json:", "-"], input)
}

#[test]
fn generated_versions_validate_typed_resources_and_kubernetes_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut crd = resource("example.org", "Namespaced");
    let mut version = crd["spec"]["versions"][0].clone();
    version["name"] = json!("v2beta1");
    crd["spec"]["versions"]
        .as_array_mut()
        .unwrap()
        .push(version);
    let generated = generate(root, &crd);
    assert!(generated.status.success(), "{generated:?}");
    let secondary = fs::read_to_string(root.join("v2beta1/widget.cue")).unwrap();
    assert!(secondary.contains("package v2beta1"));
    assert!(secondary.contains(r#""example.org/v2beta1""#));

    let record = json!({
        "kind":"Widget","apiVersion":"example.org/v1",
        "metadata":{"name":"example","namespace":"default"},
        "spec":{"port":"web","replicas":2,"when":"2026-03-01T12:30:00Z","options":{"free":true}}
    });
    let check = |value: &Value| {
        run(
            root,
            &["vet", "-c", "-d", "#Widget", "v1/widget.cue", "json:", "-"],
            value,
        )
    };
    let valid = check(&record);
    assert!(valid.status.success(), "{valid:?}");
    for (path, value, expected) in [
        ("/spec/port", json!(8080), true),
        ("/spec/port", json!(false), false),
        ("/spec/replicas", json!(0), false),
        ("/spec/when", json!("invalid"), false),
        ("/kind", json!("Other"), false),
        ("/apiVersion", json!("example.org/v2"), false),
    ] {
        let mut data = record.clone();
        *data.pointer_mut(path).unwrap() = value;
        let result = check(&data);
        assert_eq!(result.status.success(), expected, "{path} {result:?}");
    }
    let mut cluster = record;
    cluster["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("namespace");
    assert!(!check(&cluster).status.success());
    assert!(
        generate(root, &resource("example.org", "Cluster"))
            .status
            .success()
    );
    assert!(check(&cluster).status.success());
}

#[test]
fn group_and_schema_errors_do_not_partially_regenerate_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let first = resource("a.example", "Namespaced");
    let mut other = resource("b.example", "Cluster");
    let input = json!([other, first]);
    let result = generate(root, &input);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("a.example b.example"));
    assert!(!root.join("v1").exists());
    let result = run(
        root,
        &["get", "crd", "-g", "a.example", "json:", "-"],
        &input,
    );
    assert!(result.status.success(), "{result:?}");
    let path = root.join("v1/widget.cue");
    let original = fs::read_to_string(&path).unwrap();
    assert!(original.contains("a.example/v1"));
    other["spec"]["group"] = json!("a.example");
    other["spec"]["versions"][0]["name"] = json!("v2");
    other["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["data"] =
        json!({"type":"array"});
    let mut changed = first;
    changed["spec"]["scope"] = json!("Cluster");
    let result = generate(root, &json!([changed, other]));
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("items"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(!root.join("v2").exists());
}

#[test]
fn generated_paths_stay_in_the_selected_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir(&root).unwrap();
    let spec = resource("example.org", "Cluster");
    for (key, bad) in [
        ("/spec/names/singular", "../../escaped"),
        ("/spec/names/singular", "dir\\file"),
        ("/spec/names/kind", "Bad:kind"),
        ("/spec/versions/0/name", "../other"),
    ] {
        let mut value = spec.clone();
        *value.pointer_mut(key).unwrap() = json!(bad);
        assert!(!generate(&root, &value).status.success(), "{key}");
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    #[cfg(unix)]
    {
        let target = dir.path().join("other");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.join("v1")).unwrap();
        assert!(!generate(&root, &spec).status.success());
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }
}

#[test]
fn generated_schemas_reject_invalid_keywords_and_keep_data_opaque() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut crd = resource("example.org", "Cluster");
    for (schema, reason) in [
        (json!(true), "boolean schemas"),
        (json!({"type":"array","items":[]}), "items"),
        (json!({"type":"array","items":false}), "boolean schemas"),
        (
            json!({"type":"object","additionalProperties":"string"}),
            "additionalProperties",
        ),
        (json!({"type":"string","enum":{}}), "enum"),
        (json!({"type":"string","nullable":1}), "nullable"),
        (json!({"type":"integer","anyOf":[]}), "anyOf"),
        (
            json!({"type":"object","$ref":"#/definitions/Example"}),
            "$ref",
        ),
    ] {
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["data"] = schema;
        let result = generate(root, &crd);
        assert!(!result.status.success(), "{reason}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(reason),
            "{result:?}"
        );
        assert!(!root.join("v1").exists());
    }
    crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["data"] =
        json!({"type":"object","default":{"enum":1,"anyOf":[],"unknown":true}});
    let result = generate(root, &crd);
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn generated_files_cannot_replace_an_input_or_reuse_an_output_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let crd = resource("example.org", "Cluster");
    assert!(!generate(root, &json!([crd, crd])).status.success());
    assert!(!root.join("v1").exists());
    fs::create_dir(root.join("v1")).unwrap();
    let path = root.join("v1/widget.cue");
    fs::write(&path, crd.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rscue"))
        .args(["get", "crd", "json:", "./v1/widget.cue"])
        .current_dir(root)
        .env("CUE_REGISTRY", "none")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot replace input"));
    assert_eq!(fs::read_to_string(path).unwrap(), crd.to_string());
}

#[test]
fn generated_numeric_constraints_respect_formats_and_language_versions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut crd = resource("example.org", "Cluster");
    let fields = &mut crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"];
    fields["code"] = json!({"type":"integer","enum":[301,302]});
    fields["count"] = json!({"type":"number","format":"uint32"});
    fields["rate"] = json!({"type":"number","minimum":0,"maximum":1,"multipleOf":0.25});
    for (language, codes) in [
        ("v0.14.0", "(>=301 & <=301 | >=302 & <=302) & int"),
        ("v0.15.0", "(==301 | ==302) & int"),
    ] {
        let result = run(
            root,
            &["get", "crd", "--language-version", language, "json:", "-"],
            &crd,
        );
        assert!(result.status.success(), "{result:?}");
        let file = fs::read_to_string(root.join("v1/widget.cue")).unwrap();
        assert!(file.contains(codes), "{file}");
        assert!(file.contains("uint32"), "{file}");
        assert!(file.contains("math.MultipleOf(0.25) & >=0 & <=1"), "{file}");
    }
    let check = |count: u64, code: u64| {
        run(
            root,
            &["vet", "-c", "-d", "#Widget", "v1/widget.cue", "json:", "-"],
            &json!({
                "apiVersion":"example.org/v1", "kind":"Widget", "metadata":{"name":"demo"},
                "code":code,"count":count,"rate":0.5,"spec":{"port":80}
            }),
        )
    };
    assert!(check(u32::MAX as u64, 301).status.success());
    assert!(!check(1 << 32, 301).status.success());
    assert!(!check(3, 303).status.success());
}

#[test]
fn generated_list_items_validate_one_of_against_each_address() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut crd = resource("example.org", "Cluster");
    crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["addresses"] = json!({
        "type": "array", "maxItems": 2,
        "items": {
            "type": "object",
            "properties":{"type":{"type":"string"},"value":{"type":"string"}},
            "oneOf":[
                {"properties":{"type":{"enum":["IPAddress"]}}},
                {"properties":{"type":{"not":{"enum":["IPAddress"]}}}}
            ]
        }
    });
    let result = generate(root, &crd);
    assert!(result.status.success(), "{result:?}");
    let check = |addresses: Value| {
        run(
            root,
            &["vet", "-c", "-d", "#Widget", "v1/widget.cue", "json:", "-"],
            &json!({
                "apiVersion":"example.org/v1","kind":"Widget","metadata":{"name":"demo"},
                "spec":{"port":"http"},"addresses":addresses
            }),
        )
    };
    let ip = json!({"type":"IPAddress","value":"192.0.2.1"});
    let host = json!({"type":"Hostname","value":"example.org"});
    let result = check(json!([ip, host]));
    assert!(result.status.success(), "{result:?}");
    assert!(!check(json!([ip, {}])).status.success());
    assert!(!check(json!([ip, host, ip])).status.success());
}
