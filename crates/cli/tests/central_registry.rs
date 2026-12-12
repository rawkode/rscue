//! Opt-in public registry integration. No credentials or prepopulated cache needed.
use std::process::{Command, Output};

fn success(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
#[ignore = "requires HTTPS access to registry.cue.works"]
fn kubernetes_module_from_central_registry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run = |args: &[&str], offline: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rscue"));
        cmd.current_dir(root)
            .env("CUE_CACHE_DIR", root.join("cache"))
            .env("CUE_CONFIG_DIR", root.join("config"))
            .env("DOCKER_CONFIG", root.join("docker"))
            .env_remove("CUE_REGISTRY");
        if offline {
            cmd.env("CUE_REGISTRY", "none");
        }
        cmd.args(args).output().unwrap()
    };
    success(run(&["mod", "init", "example.org/registry-test"], false));
    success(run(&["mod", "get", "cue.dev/x/k8s.io@v0.13.0"], false));
    let path = root.join("pod.cue");
    let valid = r#"package probe
import (
    "cue.dev/x/k8s.io/api/core/v1"
    "cue.dev/x/k8s.io/apimachinery/pkg/util/intstr"
)
ports: [intstr.#IntOrString & 8080, intstr.#IntOrString & "http"]
pod: v1.#Pod & {
    apiVersion: "v1"
    kind: "Pod"
    metadata: name: "demo"
    spec: containers: [{
        name: "web"
        image: "nginx"
        ports: [{containerPort: 8080}]
    }]
}
"#;
    std::fs::write(&path, valid).unwrap();
    let online = success(run(&["export", "."], false));
    let data: serde_json::Value = serde_json::from_slice(&online).unwrap();
    assert_eq!(data["ports"], serde_json::json!([8080, "http"]));
    assert_eq!(data["pod"]["kind"], "Pod");
    assert_eq!(online, success(run(&["export", "."], true)));
    for (old, new, diagnostic) in [
        (
            "containerPort: 8080",
            "containerPort: \"bad\"",
            "containerPort",
        ),
        ("& \"http\"", "& false", "matchN"),
    ] {
        std::fs::write(&path, valid.replace(old, new)).unwrap();
        let invalid = run(&["export", "."], true);
        assert_eq!(invalid.status.code(), Some(1));
        let error = String::from_utf8_lossy(&invalid.stderr);
        assert!(error.contains(diagnostic), "{error}");
    }
}
