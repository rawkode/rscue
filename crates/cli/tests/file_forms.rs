//! Input restrictions apply to the original CUE syntax, before evaluation.
//! Output restrictions depend on both the command and the selected encoding.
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

#[test]
fn restrictions_follow_input_scopes_and_explicit_encodings() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("data.cue"), "a: 1\n").unwrap();
    std::fs::write(cwd.join("expr.cue"), "b: 1 + 2\n").unwrap();
    std::fs::write(cwd.join("expr"), "b: 1 + 2\n").unwrap();
    std::fs::write(cwd.join("ref.cue"), "x: 2\ny: x\n").unwrap();
    std::fs::write(cwd.join("other.json"), r#"{"answer":42}"#).unwrap();
    for cmd in ["eval", "vet", "def", "export", "trim"] {
        let out = run(cwd, &[cmd, "data:", "./ref.cue"]);
        assert!(!out.status.success(), "{cmd} {out:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.stderr,
            b"references not allowed in data mode:\n    ./ref.cue:2:4\n"
        );
    }
    for args in [
        &["data:", "data.cue", "expr.cue"][..],
        &["cue+data:", "expr"],
        &["data+cue:", "./expr.cue"],
    ] {
        let out = run(cwd, &[&["eval"], args].concat());
        assert!(!out.status.success(), "{args:?} {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .starts_with("expressions not allowed in data mode:"),
            "{out:?}"
        );
    }
    // A new qualifier ends the previous scope. rscue also accepts a
    // single-file joined qualifier, without changing the following inputs.
    for args in [
        &["eval", "data:", "data.cue", "schema:", "expr.cue"][..],
        &["eval", "data:data.cue", "expr.cue"],
    ] {
        let out = run(cwd, args);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"a: 1\nb: 3\n");
    }
    for arg in ["graph:", "dag:", "schema:"] {
        let out = run(cwd, &["eval", arg, "ref.cue"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"x: 2\ny: 2\n");
    }
    let out = run(cwd, &["eval", "data:", "other.json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"answer: 42\n");
}

#[test]
fn output_forms_respect_the_encoding_and_command() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("x.cue"), "#D: int\na: 4\nb: a\n").unwrap();
    for encoding in ["graph", "cue+graph", "graph+cue"] {
        let out = run(cwd, &["def", "--out", encoding, "x.cue"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"a: 4\nb: 4\n");
    }
    for encoding in ["graph", "data+json", "json+data", "json+schema"] {
        let out = run(cwd, &["export", "--out", encoding, "x.cue"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
            serde_json::json!({"a":4,"b":4})
        );
    }
    for (cmd, encoding, reason) in [
        ("export", "cue+graph", "form \"graph\" is not supported"),
        ("eval", "data", "form \"data\" is not supported"),
        ("def", "dag+cue", "form \"dag\" is not supported"),
        ("eval", "data+schema", "invalid tag combination"),
        ("export", "cue+json", "invalid tag combination"),
    ] {
        let out = run(cwd, &[cmd, "--out", encoding, "x.cue"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{out:?}"
        );
    }
}

#[test]
fn type_errors_have_bounded_previews_and_do_not_clobber_output() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let file = cwd.join("out.txt");
    std::fs::write(&file, "keep me").unwrap();
    std::fs::write(cwd.join("x.cue"), "v: {a: 1, b: [true, \"two words\"]}\n").unwrap();
    for (encoding, expected) in [("text", "string"), ("binary+data", "(string|bytes)")] {
        let out = run(
            cwd,
            &[
                "export", "-f", "-e", "v", "--out", encoding, "-o", "out.txt", "x.cue",
            ],
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            format!(
                "v: cannot use value {{a:1,b:[true,\"two words\"]}} (type struct) as {expected}\n"
            )
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
    }
    std::fs::write(
        cwd.join("x.cue"),
        format!("s: \"{}\"\n", "abc".repeat(10_000)),
    )
    .unwrap();
    let out = run(cwd, &["export", "--out", "text", "x.cue"]);
    assert!(!out.status.success());
    assert_eq!(
        out.stderr,
        b"cannot use value ... (type struct) as string\n"
    );
}
