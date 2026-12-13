use std::path::{Path, PathBuf};
use std::process::Command;

fn rscue_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rscue")
}

struct FixtureDir(tempfile::TempDir);

impl FixtureDir {
    fn new(prefix: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("rscue-cli-{prefix}-"))
            .tempdir()
            .unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let full = self.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, contents).unwrap();
        full
    }
}

fn run_rscue(work_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(rscue_bin())
        .args(args)
        .current_dir(work_dir)
        .output()
        .expect("failed to execute rscue binary")
}

fn run_go_cue(work_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("/go/bin/cue")
        .args(args)
        .current_dir(work_dir)
        .output()
        .expect("failed to execute /go/bin/cue")
}

#[test]
fn e2e_version_command() {
    let dir = FixtureDir::new("version");
    let out = run_rscue(dir.path(), &["version"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(concat!("rscue version ", env!("CARGO_PKG_VERSION"))),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("CUE language version v0.18.0"), "stdout: {stdout}");
    assert!(stdout.contains("Rust version"), "stdout: {stdout}");
    assert!(stdout.contains("TARGET"), "stdout: {stdout}");
}

#[test]
fn e2e_eval_flags_formats_multiroot_tags_and_outfile() {
    let dir = FixtureDir::new("eval");
    dir.write(
        "main.cue",
        r#"package app
a: 1 @tag(custom)
b: "hello"
env: string @tag(env)
os: string @tag(os, var=os)
flagTag: bool | *false @tag(enable, type=bool)
opt?: string
_hidden: 99
#Def: {
    x: string
}
inc: int
"#,
    );
    dir.write(
        "main_test.cue",
        "package app\nfromTest: true\n",
    );
    dir.write(
        "main_tool.cue",
        "package app\nfromTool: true\n",
    );
    dir.write("multi_pkg/p1.cue", "package p1\nx: 10\n");
    dir.write("multi_pkg/p2.cue", "package alt\ny: 20\n");
    dir.write("tree/one/a.cue", "package one\nv: 1\n");
    dir.write("tree/two/b.cue", "package two\nv: 2\n");

    // 1. Default `.` with `-t` and `-T`
    let out = run_rscue(
        dir.path(),
        &["eval", "-t", "env=prod", "-t", "enable", "-T"],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        s,
        format!(
            "a:       1\nb:       \"hello\"\nenv:     \"prod\"\nos:      \"{}\"\nflagTag: true\n#Def: x: string\ninc: int\n",
            std::env::consts::OS,
        )
    );
    assert!(!s.contains("_hidden:"), "stdout: {s}");
    assert!(!s.contains("opt?:"), "stdout: {s}");
    assert!(!s.contains("@tag"), "stdout: {s}");
    assert!(!s.contains("fromTest"), "stdout: {s}");
    assert!(!s.contains("fromTool"), "stdout: {s}");

    // 2. `-a`, `-A`, `-H`, `-O`, `--tests`, `--tools`
    let out_all = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-a", "-A", "--tests", "--tools"],
    );
    assert!(out_all.status.success(), "stderr: {}", String::from_utf8_lossy(&out_all.stderr));
    let sa = String::from_utf8_lossy(&out_all.stdout);
    assert!(sa.contains("_hidden:  99"), "stdout: {sa}");
    assert!(sa.contains("opt?:"), "stdout: {sa}");
    assert!(sa.contains("@tag(custom)"), "stdout: {sa}");
    assert!(sa.contains("fromTest: true"), "stdout: {sa}");
    assert!(sa.contains("fromTool: true"), "stdout: {sa}");

    let out_ho = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-H", "-O"],
    );
    assert!(out_ho.status.success());
    let sho = String::from_utf8_lossy(&out_ho.stdout);
    assert!(sho.contains("_hidden: 99"));
    assert!(sho.contains("opt?:"));

    // 3. `-c` fails on `inc: int`, succeeds with `-e b`
    let out_c_fail = run_rscue(dir.path(), &["eval", "-t", "env=dev", "-T", "-c"]);
    assert!(!out_c_fail.status.success());
    assert!(out_c_fail.stdout.is_empty());
    assert!(!out_c_fail.stderr.is_empty());

    let out_expr_c = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-c", "-e", "a", "-e", "b"],
    );
    assert!(out_expr_c.status.success(), "stderr: {}", String::from_utf8_lossy(&out_expr_c.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out_expr_c.stdout),
        "// a\n1\n// b\n\"hello\"\n"
    );

    // 4. `--out json`, `--out yaml`, `--out text`, `-o <file>`, `-o -`
    let out_text = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-e", "b", "--out", "text"],
    );
    assert!(out_text.status.success());
    assert_eq!(String::from_utf8_lossy(&out_text.stdout), "hello\n");

    let out_file = run_rscue(
        dir.path(),
        &[
            "eval",
            "-t",
            "env=dev",
            "-T",
            "-e",
            "env",
            "--out",
            "json",
            "-o",
            "result.json",
        ],
    );
    assert!(out_file.status.success());
    assert!(out_file.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("result.json")).unwrap(),
        "\"dev\"\n"
    );

    let out_dash = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-e", "a", "--out", "yaml", "-o", "-"],
    );
    assert!(out_dash.status.success());
    assert_eq!(String::from_utf8_lossy(&out_dash.stdout), "1\n");

    // 5. `:pkg` qualifier and `-p` package output header
    let out_qual = run_rscue(dir.path(), &["eval", "./multi_pkg:alt", "-p", "custom"]);
    assert!(out_qual.status.success(), "stderr: {}", String::from_utf8_lossy(&out_qual.stderr));
    let sq = String::from_utf8_lossy(&out_qual.stdout);
    assert!(sq.starts_with("package custom\n\n"), "stdout: {sq}");
    assert!(sq.contains("y: 20"), "stdout: {sq}");

    // 6. `./...` multi-root output
    let out_tree = run_rscue(dir.path(), &["eval", "./tree/..."]);
    assert!(out_tree.status.success(), "stderr: {}", String::from_utf8_lossy(&out_tree.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out_tree.stdout),
        "v: 1\n// ---\nv: 2\n"
    );

    let out_tree_yaml = run_rscue(dir.path(), &["eval", "./tree/...", "--out", "yaml"]);
    assert!(out_tree_yaml.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_tree_yaml.stdout),
        "v: 1\n---\nv: 2\n"
    );

    // 7. Rich diagnostic with line/col snippet and `-E` all-errors
    dir.write("bad.cue", "x: 1 & 2\ny: \"a\" & \"b\"\n");
    let out_bad = run_rscue(dir.path(), &["eval", "-E", "bad.cue"]);
    assert!(!out_bad.status.success());
    assert!(out_bad.stdout.is_empty());
    let err_s = String::from_utf8_lossy(&out_bad.stderr);
    assert!(err_s.contains("bad.cue:"), "stderr: {err_s}");
    assert!(err_s.contains("conflicting"), "stderr: {err_s}");

    // 8. `-e` emits empty stderr with no spurious `__` diagnostics, while real user `__` errors surface
    let out_clean_e = run_rscue(dir.path(), &["eval", "-t", "env=dev", "-T", "-e", "a"]);
    assert!(out_clean_e.status.success());
    assert!(
        out_clean_e.stderr.is_empty(),
        "unexpected stderr on -e: {}",
        String::from_utf8_lossy(&out_clean_e.stderr)
    );

    dir.write("reserved.cue", "__user_bad: 1\n");
    let out_reserved_file = run_rscue(dir.path(), &["eval", "reserved.cue"]);
    assert!(!out_reserved_file.status.success());
    let res_err = String::from_utf8_lossy(&out_reserved_file.stderr);
    assert!(
        res_err.contains("identifiers starting with '__' are reserved"),
        "expected __ reserved error for file, got: {res_err}"
    );

    let out_reserved_expr = run_rscue(
        dir.path(),
        &["eval", "-t", "env=dev", "-T", "-e", "{ __user_bad: 1 }"],
    );
    assert!(!out_reserved_expr.status.success());
    let expr_err = String::from_utf8_lossy(&out_reserved_expr.stderr);
    assert!(
        expr_err.contains("identifiers starting with '__' are reserved"),
        "expected __ reserved error for -e, got: {expr_err}"
    );
}

#[test]
fn e2e_export_formats_escape_compact_and_data_inputs() {
    let dir = FixtureDir::new("export");
    dir.write(
        "cfg.cue",
        r#"package cfg
#User: {
    name: string
    age: int & >=0
}
greeting: "<b>hi & bye</b>"
num: 42
"#,
    );
    dir.write("user.json", r#"{"name": "Alice", "age": 30}"#);
    dir.write("users.yaml", "name: A\nage: 1\n---\nname: B\nage: 2\n");

    // Pretty 4-space default JSON
    let out_pretty = run_rscue(dir.path(), &["export", "cfg.cue"]);
    assert!(out_pretty.status.success(), "stderr: {}", String::from_utf8_lossy(&out_pretty.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out_pretty.stdout),
        "{\n    \"greeting\": \"<b>hi & bye</b>\",\n    \"num\": 42\n}\n"
    );

    // `--compact` and `--escape`
    let out_cmp = run_rscue(dir.path(), &["export", "--compact", "--escape", "cfg.cue"]);
    assert!(out_cmp.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out_cmp.stdout),
        "{\"greeting\":\"\\u003cb\\u003ehi \\u0026 bye\\u003c/b\\u003e\",\"num\":42}\n"
    );

    // `--out yaml`, `--out cue`, `--out text`
    let out_yaml = run_rscue(dir.path(), &["export", "--out", "yaml", "-e", "num", "cfg.cue"]);
    assert!(out_yaml.status.success());
    assert_eq!(String::from_utf8_lossy(&out_yaml.stdout), "42\n");

    let out_cue = run_rscue(dir.path(), &["export", "--out", "cue", "cfg.cue"]);
    assert!(out_cue.status.success());
    assert!(!String::from_utf8_lossy(&out_cue.stdout).contains("#User"));

    let out_text = run_rscue(dir.path(), &["export", "--out", "text", "-e", "greeting", "cfg.cue"]);
    assert!(out_text.status.success());
    assert_eq!(String::from_utf8_lossy(&out_text.stdout), "<b>hi & bye</b>\n");

    // `-d #User` with JSON & multi-doc YAML
    let out_schema = run_rscue(dir.path(), &["export", "-d", "#User", "cfg.cue", "user.json"]);
    assert!(out_schema.status.success(), "stderr: {}", String::from_utf8_lossy(&out_schema.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out_schema.stdout).unwrap();
    assert_eq!(v, serde_json::json!({"name": "Alice", "age": 30}));

    let out_yaml_docs = run_rscue(
        dir.path(),
        &["export", "-d", "#User", "--out", "yaml", "cfg.cue", "users.yaml"],
    );
    assert!(out_yaml_docs.status.success(), "stderr: {}", String::from_utf8_lossy(&out_yaml_docs.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out_yaml_docs.stdout),
        "name: A\nage: 1\n---\nname: B\nage: 2\n"
    );
}

#[test]
fn e2e_vet_valid_invalid_and_mixed_json_yaml() {
    let dir = FixtureDir::new("vet");
    dir.write(
        "schema.cue",
        r#"name: string
port: int & >=1 & <=65535
"#,
    );
    dir.write("ok1.json", r#"{"name": "api", "port": 8080}"#);
    dir.write("ok2.json", r#"{"name": "web", "port": 443}"#);
    dir.write("bad.json", r#"{"name": "bad", "port": 99999}"#);
    dir.write("multi.yaml", "name: svc1\nport: 80\n---\nname: svc2\nport: 443\n");
    dir.write(
        "defs.cue",
        "#Cfg: {\n    name: string\n    port: int & >=1\n}\n",
    );
    dir.write("inc.cue", "x: string\n");

    // Incomplete CUE: default `vet` fails, `-c` shows diagnostic and fails, `-c=false` passes
    let v_def = run_rscue(dir.path(), &["vet", "inc.cue"]);
    assert!(!v_def.status.success());
    assert!(String::from_utf8_lossy(&v_def.stderr).contains("incomplete"));

    let v_c = run_rscue(dir.path(), &["vet", "-c", "inc.cue"]);
    assert!(!v_c.status.success());
    assert!(String::from_utf8_lossy(&v_c.stderr).contains("x: incomplete value string"));

    let v_cf = run_rscue(dir.path(), &["vet", "-c=false", "inc.cue"]);
    assert!(v_cf.status.success());
    assert!(v_cf.stdout.is_empty());
    assert!(v_cf.stderr.is_empty());

    // Multiple JSON files validated independently against schema.cue
    let v_ok = run_rscue(dir.path(), &["vet", "schema.cue", "ok1.json", "ok2.json"]);
    assert!(v_ok.status.success(), "stderr: {}", String::from_utf8_lossy(&v_ok.stderr));

    let v_multi = run_rscue(dir.path(), &["vet", "schema.cue", "multi.yaml"]);
    assert!(v_multi.status.success(), "stderr: {}", String::from_utf8_lossy(&v_multi.stderr));

    let v_bad = run_rscue(dir.path(), &["vet", "schema.cue", "bad.json"]);
    assert!(!v_bad.status.success());
    assert!(!v_bad.stderr.is_empty());

    // `-d #Cfg` against defs.cue
    let v_def_ok = run_rscue(dir.path(), &["vet", "-d", "#Cfg", "defs.cue", "ok1.json"]);
    assert!(v_def_ok.status.success(), "stderr: {}", String::from_utf8_lossy(&v_def_ok.stderr));

    let v_def_bad = run_rscue(dir.path(), &["vet", "-d", "#Cfg", "defs.cue", "bad.json"]);
    assert!(v_def_bad.status.success()); // 99999 >= 1 passes #Cfg
    dir.write("neg.json", r#"{"name": "neg", "port": 0}"#);
    let v_def_neg = run_rscue(dir.path(), &["vet", "-d", "#Cfg", "defs.cue", "neg.json"]);
    assert!(!v_def_neg.status.success());

    // Data without schema fails
    let v_no_schema = run_rscue(dir.path(), &["vet", "ok1.json"]);
    assert!(!v_no_schema.status.success());
}

#[test]
fn e2e_differential_rawkode_academy_and_intar_dev_and_tartan_vet() {
    let has_go_cue = Path::new("/go/bin/cue").exists();
    let rawkode = Path::new("/home/antigravity/fixtures/rawkode-academy");
    if rawkode.exists() {
        for (rscue_target, go_target) in [
            (".", "."),
            ("./projects/rawkode.academy", "./projects/rawkode.academy/"),
            ("./projects/rawkode.academy/website", "./projects/rawkode.academy/website"),
            ("./projects/rawkode.academy/api", "./projects/rawkode.academy/api"),
            ("./projects/rawkode.academy/content", "./projects/rawkode.academy/content"),
            ("./projects/rawkode.academy/identity", "./projects/rawkode.academy/identity"),
            ("./projects/dern", "./projects/dern"),
            ("./projects/sough", "./projects/sough"),
            ("./projects/tartan", "./projects/tartan"),
        ] {
            let r_out = run_rscue(rawkode, &["export", rscue_target]);
            assert!(
                r_out.status.success(),
                "rscue export {rscue_target} failed: {}",
                String::from_utf8_lossy(&r_out.stderr)
            );
            let r_json: serde_json::Value = serde_json::from_slice(&r_out.stdout)
                .unwrap_or_else(|e| panic!("invalid JSON from rscue on {rscue_target}: {e}"));
            if has_go_cue {
                let g_out = run_go_cue(rawkode, &["export", "--out", "json", go_target]);
                assert!(
                    g_out.status.success(),
                    "/go/bin/cue export {go_target} failed: {}",
                    String::from_utf8_lossy(&g_out.stderr)
                );
                let g_json: serde_json::Value = serde_json::from_slice(&g_out.stdout)
                    .unwrap_or_else(|e| panic!("invalid JSON from go cue on {go_target}: {e}"));
                assert_eq!(r_json, g_json, "JSON mismatch for rawkode-academy {rscue_target}");
            }

            // `rscue eval --out json` and `rscue vet` must also succeed on concrete packages
            let r_eval = run_rscue(rawkode, &["eval", "--out", "json", rscue_target]);
            assert!(r_eval.status.success(), "rscue eval {rscue_target} failed");
            let r_vet = run_rscue(rawkode, &["vet", rscue_target]);
            assert!(
                r_vet.status.success(),
                "rscue vet {rscue_target} failed: {}",
                String::from_utf8_lossy(&r_vet.stderr)
            );
        }
    }

    let intar = Path::new("/home/antigravity/fixtures/intar-dev");
    if intar.exists() {
        let r_out = run_rscue(intar, &["export", "."]);
        assert!(r_out.status.success(), "stderr: {}", String::from_utf8_lossy(&r_out.stderr));
        let r_json: serde_json::Value = serde_json::from_slice(&r_out.stdout).unwrap();
        if has_go_cue {
            let g_out = run_go_cue(intar, &["export", "--out", "json", "."]);
            assert!(g_out.status.success());
            let g_json: serde_json::Value = serde_json::from_slice(&g_out.stdout).unwrap();
            assert_eq!(r_json, g_json, "JSON mismatch for intar-dev");
        }

        assert!(run_rscue(intar, &["vet", "."]).status.success());
        assert!(run_rscue(intar, &["eval", "./ci"]).status.success());
        assert!(run_rscue(intar, &["vet", "-c=false", "./ci"]).status.success());
    }

    let tartan_types = Path::new("/home/antigravity/fixtures/rawkode-academy/projects/tartan/cue/types");
    if tartan_types.exists() {
        let mut valid_count = 0usize;
        for entry in std::fs::read_dir(tartan_types.join("testdata/valid")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) != Some("cue") {
                continue;
            }
            valid_count += 1;
            let rel = format!("./testdata/valid/{}", p.file_name().unwrap().to_string_lossy());
            let vet = run_rscue(tartan_types, &["vet", &rel]);
            assert!(
                vet.status.success(),
                "tartan valid vet failed on {rel}: {}",
                String::from_utf8_lossy(&vet.stderr)
            );
        }
        assert_eq!(valid_count, 13);

        let mut invalid_count = 0usize;
        for entry in std::fs::read_dir(tartan_types.join("testdata/invalid")).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) != Some("cue") {
                continue;
            }
            invalid_count += 1;
            let rel = format!("./testdata/invalid/{}", p.file_name().unwrap().to_string_lossy());
            let vet = run_rscue(tartan_types, &["vet", "-c", &rel]);
            assert!(
                !vet.status.success(),
                "tartan invalid case {rel} unexpectedly passed rscue vet -c"
            );
            assert!(
                !vet.stderr.is_empty(),
                "tartan invalid case {rel} exited non-zero but produced empty stderr"
            );
        }
        assert_eq!(invalid_count, 52);
    }
}

#[test]
fn eval_and_export_render_multiple_expressions_as_a_batch() {
    let dir = FixtureDir::new("batch-render");
    dir.write("main.cue", "a: {x: \"<&>\"}\nb: {x: 2}\nbad: string\n");
    for (flags, expected) in [
        (&["eval"][..], "// a\nx: \"<&>\"\n// b\nx: 2\n"),
        (&["export", "--out", "cue"], "x: \"<&>\"\n// ---\nx: 2\n"),
        (&["eval", "--out", "yaml"], "x: <&>\n---\nx: 2\n"),
        (
            &["export", "--compact", "--escape"],
            "{\"x\":\"\\u003c\\u0026\\u003e\"}\n{\"x\":2}\n",
        ),
    ] {
        let mut args = flags.to_vec();
        args.extend(["-e", "a", "-e", "b", "main.cue"]);
        let output = run_rscue(dir.path(), &args);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty());
    }

    dir.write("output.json", "existing\n");
    dir.write("text.cue", "ok: \"first\"\nwrong: 1\n");
    for (args, error) in [
        (
            &["-e", "a", "-e", "bad", "main.cue"][..],
            "bad: incomplete value string:\n    ./main.cue:3:6\n",
        ),
        (
            &["--out", "text", "-e", "ok", "-e", "wrong", "text.cue"],
            "wrong: cannot use value 1 (type int) as string:\n    ./text.cue:2:8\n",
        ),
    ] {
        let mut command = vec!["export", "-o", "output.json"];
        command.extend_from_slice(args);
        let output = run_rscue(dir.path(), &command);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, error.as_bytes());
        assert_eq!(
            std::fs::read(dir.path().join("output.json")).unwrap(),
            b"existing\n"
        );
    }
}

#[test]
fn data_files_require_a_single_package_root() {
    let dir = FixtureDir::new("mixed-roots");
    dir.write("tree/a/a.cue", "package a\nx: int\n#Row: {x: int}\n");
    dir.write("tree/b/b.cue", "package b\nx: string\n#Row: {x: string}\n");
    dir.write("row.json", r#"{"x":1}"#);
    for cmd in ["vet", "eval", "export"] {
        for schema in [vec![], vec!["-d", "#Row"]] {
            let mut args = vec![cmd, "./tree/...", "row.json"];
            args.extend(schema);
            let result = run_rscue(dir.path(), &args);
            assert!(!result.status.success(), "{args:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("multiple packages"));
        }
    }
    assert!(run_rscue(dir.path(), &["vet", "./tree/a", "row.json"]).status.success());
    assert!(run_rscue(dir.path(), &["vet", "-c=false", "./tree/..."]).status.success());
}

#[test]
fn yaml_document_markers_round_trip_as_strings() {
    use rscue_core::{MaterializedValue, ValueView};
    use rscue_export::{Exporter, YamlExporter};
    use rscue_stdlib::yaml::{marshal_yaml, unmarshal_yaml};

    for s in ["---", "...", "--- hello", "... end", "---flag", "...suffix"] {
        let value = MaterializedValue::string(s);
        for yaml in [
            YamlExporter::default().export_to_string(&value).unwrap(),
            marshal_yaml(&value).unwrap(),
        ] {
            let parsed = unmarshal_yaml(yaml.as_bytes()).unwrap();
            assert_eq!(parsed.as_str(), Some(s), "{yaml:?}");
            if s.ends_with("flag") || s.ends_with("suffix") {
                assert_eq!(yaml.trim_end(), s);
            }
        }
    }
}

#[test]
fn quoted_data_keys_keep_their_kind_in_errors_and_input_locations() {
    let dir = FixtureDir::new("quoted-keys");
    dir.write(
        "cue.mod/module.cue",
        "module: \"test.example\"\nlanguage: version: \"v0.18.0\"\n",
    );
    dir.write(
        "main.cue",
        "@extern(embed)\npackage p\nx: close({}) & _ @embed(file=input.json)\n",
    );
    dir.write(
        "input.json",
        r##"{
  "_internal": 1,
  "#schema": 2,
  "a.b": 3,
  "regular": 4
}"##,
    );
    for command in ["vet", "export"] {
        let result = run_rscue(dir.path(), &[command, "-E", "."]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        let stderr = String::from_utf8(result.stderr).unwrap();
        for (field, location) in [
            (r#""_internal""#, "2:3"),
            (r##""#schema""##, "3:3"),
            (r#""a.b""#, "4:3"),
            ("regular", "5:4"),
        ] {
            let expected = format!("x.{field}: field not allowed:\n    input.json:{location}");
            assert!(stderr.contains(&expected), "{command}: {stderr}");
        }
    }
}

#[test]
fn composite_conflicts_show_the_data_literal_without_evaluating_more_fields() {
    let dir = FixtureDir::new("literal-conflicts");
    dir.write(
        "cue.mod/module.cue",
        "module: \"test.example\"\nlanguage: version: \"v0.18.0\"\n",
    );
    let check = |schema: &str, json: &str| {
        dir.write("data.json", json);
        dir.write("z.cue", &format!("@extern(embed)\npackage p\n\n{schema}\n"));
        let result = run_rscue(dir.path(), &["vet", "-c", "."]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        String::from_utf8(result.stderr).unwrap()
    };
    let schema = "v: {x: bool} & _ @embed(file=data.json)";
    let data = r#"{"x":{"a.b":[1,true], "_meta":{"name":"api"}}}"#;
    assert_eq!(
        check(schema, data),
        "v.x: conflicting values bool and {\"a.b\":[1,true],\"_meta\":{name:\"api\"}} (mismatched types bool and struct):\n    ./z.cue:4:8\n    data.json:1:6\n"
    );
    assert_eq!(
        check(
            "v: _ @embed(file=data.json)\nv: x: bool",
            r#"{"x":[{"a":1}]}"#
        ),
        "v.x: conflicting values [{a:1}] and bool (mismatched types list and bool):\n    ./z.cue:5:7\n    data.json:1:6\n"
    );
    let large = format!(r#"{{"x":{{"long":"{}"}}}}"#, "x".repeat(4096));
    let error = check(schema, &large);
    assert!(
        error.contains("mismatched types") && error.len() < 256,
        "{error}"
    );
    let error = check("v: {x: bool} & {x: {y: string}}", "{}");
    assert!(
        error.contains("mismatched types") && !error.contains("{y:"),
        "{error}"
    );
}

#[test]
fn embedded_diagnostics_distinguish_keys_values_and_missing_fields() {
    let dir = FixtureDir::new("embed");
    dir.write(
        "cue.mod/module.cue",
        "module: \"test.example\"\nlanguage: version: \"v0.18.0\"\n",
    );
    dir.write("cfg/a.json", "{\n  \"\\u0069d\": 3,\n  \"items\": [{}]\n}");
    dir.write("cfg/b.yaml", "tag: true\n");
    dir.write("cfg/c.toml", "[service]\nport=8080\n");
    let run = |body: &str| {
        dir.write(
            "main.cue",
            &format!("@extern(embed)\npackage p\n\n{body}\n"),
        );
        let result = run_rscue(dir.path(), &["vet", "-c", "."]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        String::from_utf8(result.stderr).unwrap()
    };
    for (body, locations) in [
        (
            r#"x: {items:[...{id!: int}]} & _ @embed(file="cfg/a.json")"#,
            &["cfg/a.json:3:13"][..],
        ),
        (
            r#"x: {id:string} & _ @embed(file="cfg/a.json")"#,
            &["cfg/a.json:2:14"][..],
        ),
        (
            r#"x: close({items?: _}) & _ @embed(file="cfg/a.json")"#,
            &["cfg/a.json:2:4"][..],
        ),
        (
            r#"x: {service: port:string} & _ @embed(file="cfg/c.toml")"#,
            &["cfg/c.toml:2:6"][..],
        ),
        (
            r#"x: {missing!: int}
x: _ @embed(file="cfg/a.json")
x: _ @embed(file="cfg/b.yaml")"#,
            &["cfg/a.json:1:1", "cfg/b.yaml:1:1"][..],
        ),
        (
            r#"x: [string]: {missing!: int}
x: _ @embed(glob="cfg/*.yaml")"#,
            &["cfg/b.yaml:1:1"][..],
        ),
    ] {
        let stderr = run(body);
        for location in locations {
            assert_eq!(stderr.matches(location).count(), 1, "{body}\n{stderr}");
        }
    }
}

#[test]
fn vet_collects_errors_across_independent_rows() {
    let dir = FixtureDir::new("row-errors");
    dir.write("schema.cue", "x: int\n#Row: {x: int}\n");
    dir.write("rows.jsonl", "{\"x\":\"bad\"}\n{\"x\":2}\n{\"x\":false}\n");
    for schema in [&[][..], &["-d", "#Row"][..]] {
        let mut args = vec!["vet", "-E", "schema.cue", "rows.jsonl"];
        args.extend(schema);
        let output = run_rscue(dir.path(), &args);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert_eq!(errors.matches("conflicting values").count(), 2, "{errors}");
        assert!(errors.contains("string") && errors.contains("bool"), "{errors}");
    }
}

#[test]
fn match_n_preserves_values_and_counts_every_schema() {
    let dir = FixtureDir::new("match-n");
    dir.write("main.cue", include_str!("fixtures/differential/match_n.cue"));
    let out = run_rscue(dir.path(), &["export", "main.cue"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"result": {
            "ports": [8080, "http"], "choice": {"http": 80}, "overlap": 42,
            "flag": true, "negative": -1, "nested": ["x"], "untouched": {},
            "optional": {}, "nestedObject": {"child": {}}, "defaults": {"x": 1},
            "element": [{"x": 1}], "list": [[{}]]
        }})
    );

    for (expr, matches) in [
        ("matchN(1, [int, string]) & true", 0),
        ("1 & matchN(1, [int, number])", 2),
        ("matchN(1, [int, int]) & 3", 2),
        ("matchN(1, [{x!: int}]) & {}", 0),
        ("matchN(1, [{x: {y: int}}]) & {x: {y: false}}", 0),
        ("matchN(1, [[int]]) & [false]", 0),
        ("matchN(0, [>0]) & 1", 1),
        ("bool & matchN(1, [true]) & false", 0),
    ] {
        dir.write("main.cue", &format!("value: {expr}"));
        let out = run_rscue(dir.path(), &["export", "main.cue"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{expr}");
        assert!(err.contains(&format!("{matches} matched")), "{expr}: {err}");
    }
}

#[test]
fn match_n_retains_unapplied_arguments_and_checks_arity() {
    let dir = FixtureDir::new("match-n");
    dir.write("main.cue", "v: matchN(1, [int, string])");
    let out = run_rscue(dir.path(), &["eval", "main.cue"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("matchN(1, [int, string])"));
    for expr in ["matchN()", "matchN(1)", "matchN(1, 2)", "matchN(1, 1, [int])"] {
        dir.write("main.cue", &format!("v: {expr} & 1"));
        let out = run_rscue(dir.path(), &["export", "main.cue"]);
        assert!(!out.status.success(), "{expr}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("matchN"));
    }
}

#[test]
fn recursive_match_n_checks_each_subject_once() {
    let dir = FixtureDir::new("recursive-match-n");
    dir.write("main.cue", "#A: matchN(1, [#A, int])\na: #A & 1");
    let out = run_rscue(dir.path(), &["export", "main.cue"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("2 matched"));
}

#[test]
fn selection_preserves_root_and_expression_order() {
    let dir = FixtureDir::new("selected-roots");
    for i in 1..=5 {
        dir.write(
            &format!("tree/p{i}/a.cue"),
            &format!("package p{i}\nx: {i}\n"),
        );
    }
    let result = run_rscue(
        dir.path(),
        &["export", "-e", "x", "-e", "x + 10", "./tree/..."],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, b"1\n11\n2\n12\n3\n13\n4\n14\n5\n15\n");
}

#[test]
fn stream_multiple_values_and_reject_late_parse_errors() {
    let dir = FixtureDir::new("stream");
    dir.write("schema.cue", "#Row: {x: string}\n");
    let args = ["vet", "-d", "#Row", "schema.cue", "rows.jsonl"];
    dir.write(
        "rows.jsonl",
        "\n{\n\"x\": \"}\\\"{\"\n} {\"x\":\"two\"}\n\n{\"x\":\"three\"}",
    );
    let output = run_rscue(dir.path(), &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    dir.write("rows.jsonl", "{\"x\":\"first\"}\n{\"x\":");
    let output = run_rscue(dir.path(), &args);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rows.jsonl"));
}

#[test]
fn validation_preserves_struct_constraints_and_data_bindings() {
    let dir = FixtureDir::new("schema");
    for (schema, data, valid) in [
        ("close({x: int})", r#"{"x":1,"extra":2}"#, false),
        ("{[string]: int}", "1", false),
        ("x: y", r#"{"y":3}"#, true),
        ("x: int\ny: int & >x", r#"{"x":3,"y":2}"#, false),
        ("x: int\ny: int & >x", r#"{"x":3,"y":4}"#, true),
    ] {
        dir.write("s.cue", schema);
        dir.write("d.json", data);
        let output = run_rscue(dir.path(), &["vet", "s.cue", "d.json"]);
        assert_eq!(
            output.status.success(),
            valid,
            "{schema} {data} {:?}",
            output.stderr
        );
    }
}

#[test]
fn failed_late_export_leaves_destination_untouched() {
    let dir = FixtureDir::new("partial");
    dir.write("s.cue", "x: 1\ny: string\n");
    dir.write("out.json", "original");
    let result = run_rscue(
        dir.path(),
        &[
            "export", "-e", "x", "-e", "y", "--force", "-o", "out.json", "s.cue",
        ],
    );
    assert!(!result.status.success());
    assert_eq!(
        std::fs::read(dir.path().join("out.json")).unwrap(),
        b"original"
    );
}

#[test]
fn match_if_checks_only_the_selected_schema_without_adding_fields() {
    let dir = FixtureDir::new("match-if");
    dir.write(
        "main.cue",
        include_str!("fixtures/differential/match_if.cue"),
    );
    let out = run_rscue(dir.path(), &["export", "main.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["result"]["unchanged"], serde_json::json!({}));
    for expr in [
        "matchIf(int, >0, _) & -1",
        "matchIf(int, _, bool) & \"no\"",
        "matchIf({x!: >2}, {y!: 5}, {y!: 1}) & {x: 10, y: 1}",
        "matchIf({x!: >2}, {y!: 5}, {y!: 1}) & {x: 2, y: 5}",
        "matchIf({x!: >2}, {y!: 5}, {y!: 1}) & {}",
        "matchIf(true, false)",
        "matchIf(1, 2, 3, 4)",
    ] {
        dir.write("main.cue", &format!("v: {expr}"));
        let out = run_rscue(dir.path(), &["export", "main.cue"]);
        assert!(!out.status.success(), "{expr}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("matchIf"),
            "{expr}"
        );
    }
    dir.write("main.cue", "#Row: {port: matchIf(int, >0, string)}");
    dir.write(
        "data.jsonl",
        "{\"port\":80}\n{\"port\":\"http\"}\n{\"port\":0}\n",
    );
    let out = run_rscue(dir.path(), &["vet", "-d", "#Row", "main.cue", "data.jsonl"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("matchIf"));
}

#[test]
fn tags_are_checked_against_build_conditions_and_injection_sites() {
    let dir = FixtureDir::new("tag-use");
    dir.write(
        "main.cue",
        "package app\nenv: string @tag(env,short=prod|dev)\nx: 1\n",
    );
    dir.write(
        "excluded.cue",
        "@if(!disabled && other)\npackage app\nflag: true\n",
    );
    for flags in [
        &["-t", "prod", "-t", "disabled"][..],
        &["-t", "env=qa", "-t", "other", "-t", "disabled"],
    ] {
        let mut args = vec!["export", "-e", "x"];
        args.extend_from_slice(flags);
        let output = run_rscue(dir.path(), &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"1\n");
    }
    for (tag, error) in [
        ("staging", "tag \"staging\" not used in any file\n"),
        ("typo=value", "no tag for \"typo\"\n"),
        ("prod=bad", "no tag for \"prod\"\n"),
    ] {
        for command in ["vet", "eval", "export"] {
            let output = run_rscue(dir.path(), &[command, "-t", tag]);
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(String::from_utf8_lossy(&output.stderr), error);
        }
    }
}

#[test]
fn equality_bounds_require_values_and_compare_regular_fields() {
    let dir = FixtureDir::new("equality-bounds");
    for (expr, ok) in [
        ("==1", false),
        ("==true & bool & false", false),
        ("==null & null", true),
        ("==1 & 1.0", true),
        ("==[1, 2] & [1, 2]", true),
        ("==[1, 2] & [1]", false),
        ("=={a: 2} & {a: 2, b: 1}", false),
        ("=={a: 2} & {}", false),
        ("{b: [3], a: 2} & =={a: 2, b: [3]}", true),
        ("!={a: 2} & {a: 2}", false),
        ("!={a: 2} & {a: 3}", true),
        ("!=[1] & \"a\"", false),
    ] {
        dir.write("bound.cue", &format!("@experiment(structcmp)\nx: {expr}\n"));
        let out = run_rscue(dir.path(), &["export", "bound.cue"]);
        assert_eq!(out.status.success(), ok, "{expr}: {out:?}");
    }
}

#[test]
fn compiled_validator_preserves_equality_bounds_across_documents() {
    let dir = FixtureDir::new("compiled-eq");
    dir.write(
        "schema.cue",
        "@experiment(structcmp)\n#Row: {x: =={a: 2}}\n",
    );
    dir.write("rows.jsonl", "{\"x\":{\"a\":2}}\n{\"x\":{\"a\":2}}\n");
    let vet = || {
        run_rscue(
            dir.path(),
            &["vet", "schema.cue", "-d", "#Row", "rows.jsonl"],
        )
    };
    let ok = vet();
    assert!(ok.status.success(), "{ok:?}");
    dir.write("rows.jsonl", "{\"x\":{\"a\":2}}\n{\"x\":{\"a\":3}}\n");
    let err = vet();
    assert!(!err.status.success(), "{err:?}");
    assert!(
        String::from_utf8_lossy(&err.stderr).contains("=="),
        "{err:?}"
    );
}

#[test]
fn list_experiment_respects_definition_boundaries_and_typed_tails() {
    let dir = FixtureDir::new("open-lists");
    for (source, ok) in [
        ("a: [1] & [_, 2]", true),
        ("a: #[1] & [_, 2]", false),
        ("a: close([1]) & [_, 2]", false),
        ("#D: [1]\na: #D & [_, 2]", false),
        ("#D: [1]\na: #D... & [_, 2]", true),
        ("#D: [...int]\na: #D & [1, 2]", true),
        ("a: [...int] & [1] & [_, \"x\"]", false),
        ("a: [1, ...int]\nx: a[:]", true),
        ("a: [int, ...int]", false),
        ("a: __closeAll({b: {c: 1}}) & {b: {d: 2}}", false),
    ] {
        dir.write("in.cue", &format!("@experiment(openlists)\n{source}\n"));
        let out = run_rscue(dir.path(), &["export", "in.cue"]);
        assert_eq!(out.status.success(), ok, "{source}: {out:?}");
    }
    dir.write("in.cue", "#: [1, 2]\nx: #[0]\ny: #[1:]\n");
    let out = run_rscue(dir.path(), &["export", "in.cue"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"x": 1, "y": [2]})
    );
}

#[test]
fn composite_validators_wait_for_data_and_recheck_every_merge() {
    let dir = FixtureDir::new("deferred-validator");
    dir.write(
        "schema.cue",
        r#"
        #S: matchIf({kind: "a", ...}, {x!: int, ...}, {x!: string, ...}) & {
            kind!: string
            x!: matchN(1, [int & >0, string])
        }
        #T: matchN(1, [{a!: int, ...}]) & {a?: int, ...}
    "#,
    );
    for data in [r#"{"kind":"a","x":1}"#, r#"{"kind":"b","x":"ok"}"#] {
        dir.write("data.json", data);
        let out = run_rscue(dir.path(), &["vet", "-d", "#S", "schema.cue", "data.json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    dir.write("data.jsonl", "{\"a\":1}\n{}\n");
    let out = run_rscue(
        dir.path(),
        &["vet", "-c", "-d", "#T", "schema.cue", "data.jsonl"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("0 matched"));
    for input in [
        r#"v: #S & {kind: "b", x: 1}"#,
        "v: #T & {}",
        "_x: matchN(2, [_x, _x])\nx: 3 & _x",
        "_x: matchN(1, [_x])\nx: 3 & _x",
        "import \"list\"\nx: [...int] & list.MinItems(2)",
    ] {
        dir.write("main.cue", input);
        let out = run_rscue(dir.path(), &["export", "schema.cue", "main.cue"]);
        assert!(!out.status.success(), "{input}");
    }
}

#[test]
fn shared_labels_keep_the_ordering_edges_of_every_input_file() {
    let dir = FixtureDir::new("shared-fields");
    dir.write("a.cue", "y: 1\n#Mid: 1\nx: 1\n#End: 1\n");
    dir.write("b.cue", "x: 1\na: 1\n");
    dir.write("b.json", r#"{"x":1,"a":1}"#);
    for input in ["b.cue", "b.json"] {
        for files in [["a.cue", input], [input, "a.cue"]] {
            let out = run_rscue(dir.path(), &["eval", files[0], files[1]]);
            assert!(out.status.success(), "{:?}", out.stderr);
            let text = String::from_utf8(out.stdout).unwrap();
            let labels: Vec<_> = text.lines().map(|l| l.split_once(':').unwrap().0).collect();
            assert_eq!(labels, ["y", "#Mid", "x", "#End", "a"], "{files:?}");
            let out = run_rscue(
                dir.path(),
                &["export", "--out=json+compact", files[0], files[1]],
            );
            assert!(out.status.success(), "{:?}", out.stderr);
            assert_eq!(out.stdout, b"{\"y\":1,\"x\":1,\"a\":1}\n", "{files:?}");
        }
    }
}

#[test]
fn eval_aligns_adjacent_fields_and_compacts_nested_structs() {
    let dir = FixtureDir::new("eval-layout");
    dir.write(
        "in.cue",
        r#"a: 1
"á-á": *"x" | "y"
x: {omit?: int, name: "one"}
yy: n: "two"
items: [{a:1}, {a:2, b:3}]
nested: {a: 1, larger: 2}
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "in.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        r#"a:     1
"á-á": "x"
x: name: "one"
yy: n:   "two"
items: [{
    a: 1
}, {
    a: 2
    b: 3
}]
nested: {
    a:      1
    larger: 2
}
"#
    );
}

#[test]
fn reference_cycles_are_incomplete_but_structural_cycles_are_errors() {
    let dir = FixtureDir::new("cycle");
    dir.write("refs.cue", "a: b\nb: a\n");
    let result = run_rscue(dir.path(), &["eval", "refs.cue"]);
    assert!(result.status.success(), "{:?}", result);
    assert_eq!(String::from_utf8_lossy(&result.stdout), "a: _\nb: _\n");
    for args in [
        &["eval", "-c", "refs.cue"][..],
        &["export", "refs.cue"],
        &["vet", "-c", "refs.cue"],
    ] {
        assert!(!run_rscue(dir.path(), args).status.success(), "{args:?}");
    }
    assert!(
        run_rscue(dir.path(), &["vet", "-c=false", "refs.cue"])
            .status
            .success()
    );
    dir.write("struct.cue", "a: {b:a}\n");
    assert!(
        !run_rscue(dir.path(), &["eval", "struct.cue"])
            .status
            .success()
    );
    dir.write("hidden.cue", "#S: {a: b, b: a}\nx: 1\n");
    assert!(
        run_rscue(dir.path(), &["export", "hidden.cue"])
            .status
            .success()
    );
}

#[test]
fn output_files_infer_their_encoding_and_require_explicit_replacement() {
    let dir = FixtureDir::new("outfile");
    dir.write("input.cue", "x: 1\n");
    for command in ["eval", "export"] {
        for (name, expected) in [
            ("out.yml", "x: 1\n"),
            ("out.json", "{\n    \"x\": 1\n}\n"),
            ("json:other.yml", "{\n    \"x\": 1\n}\n"),
        ] {
            let path = dir.path().join(name.split(':').next_back().unwrap());
            let first = run_rscue(dir.path(), &[command, "input.cue", "-o", name]);
            assert!(first.status.success(), "{first:?}");
            assert!(first.stdout.is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
            std::fs::write(&path, "retain").unwrap();
            let second = run_rscue(dir.path(), &[command, "input.cue", "-o", name]);
            assert!(!second.status.success());
            assert!(String::from_utf8_lossy(&second.stderr).contains("file already exists"));
            assert_eq!(std::fs::read(&path).unwrap(), b"retain");
            let forced = run_rscue(dir.path(), &[command, "input.cue", "-o", name, "-f"]);
            assert!(forced.status.success(), "{forced:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
            std::fs::remove_file(&path).unwrap();
        }
        let absent = run_rscue(
            dir.path(),
            &[command, "-o", "missing/file.json", "input.cue"],
        );
        assert!(!absent.status.success());
        assert!(!dir.path().join("missing").exists());
    }
}

#[test]
fn only_one_concurrent_export_can_create_the_same_file() {
    let dir = FixtureDir::new("outfile-race");
    dir.write("first.cue", "first: 1\n");
    dir.write("second.cue", "second: 2\n");
    for force in [false, true] {
        let path = if force { "force.yml" } else { "normal.yml" };
        let barrier = std::sync::Barrier::new(2);
        let barrier = &barrier;
        let dir = &dir;
        let results = std::thread::scope(|scope| {
            ["first.cue", "second.cue"]
                .map(|file| {
                    scope.spawn(move || {
                        let mut args = vec!["export", "-o", path, file];
                        if force {
                            args.push("--force");
                        }
                        barrier.wait();
                        run_rscue(dir.path(), &args)
                    })
                })
                .map(|child| child.join().unwrap())
        });
        assert_eq!(
            results.iter().filter(|r| r.status.success()).count(),
            if force { 2 } else { 1 },
            "{results:?}"
        );
        for failed in results.iter().filter(|r| !r.status.success()) {
            assert!(String::from_utf8_lossy(&failed.stderr).contains("file already exists"));
        }
        let written = std::fs::read_to_string(dir.path().join(path)).unwrap();
        let winner = match written.as_str() {
            "first: 1\n" => 0,
            "second: 2\n" => 1,
            _ => panic!("incomplete output {written:?}"),
        };
        assert!(results[winner].status.success());
    }
}

#[cfg(unix)]
#[test]
fn forced_output_preserves_permissions_and_rejects_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = FixtureDir::new("outfile-mode");
    dir.write("input.cue", "x: 1\n");
    let path = dir.write("out.yaml", "original\n");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&path, dir.path().join("link.yaml")).unwrap();
    let link = run_rscue(dir.path(), &["export", "-fo", "link.yaml", "input.cue"]);
    assert!(!link.status.success());
    assert!(dir.path().join("link.yaml").is_symlink());
    assert_eq!(std::fs::read(&path).unwrap(), b"original\n");
    let file = run_rscue(dir.path(), &["export", "-fo", "out.yaml", "input.cue"]);
    assert!(file.status.success(), "{file:?}");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let dev = run_rscue(
        dir.path(),
        &["export", "--out", "json", "-o", "/dev/null", "input.cue"],
    );
    assert!(dev.status.success(), "{dev:?}");
}

#[test]
fn path_placement_respects_input_order_context_and_selection() {
    let dir = FixtureDir::new("placement");
    dir.write(
        "data.jsonl",
        "{\"kind\":\"a\",\"n\":1}\n{\"kind\":\"b\",\"n\":2}\n",
    );
    dir.write("file.cue", "kind: \"x\"\nn: 3\n");
    for (args, want) in [
        (&["-l", "kind", "-e", "b.n", "data.jsonl"][..], "2\n"),
        (&["--merge=false", "-e", "n", "data.jsonl"], "1\n2\n"),
        (
            &["-l", "wrapped:", "-e", "n", "file.cue"],
            "{\"wrapped\":3}\n",
        ),
        (
            &["-l", "kind", "file.cue"],
            "{\"x\":{\"kind\":\"x\",\"n\":3}}\n",
        ),
        (
            &[
                "--with-context",
                "-l",
                "data.kind",
                "--list",
                "-e",
                "a[0].n",
                "data.jsonl",
            ],
            "1\n",
        ),
        (
            &[
                "--with-context",
                "-l",
                "root:",
                "-l",
                r#""row\(index)-of-\(recordCount)""#,
                "-e",
                r#"root["row0-of-2"].n"#,
                "data.jsonl",
            ],
            "1\n",
        ),
    ] {
        let mut flags = vec!["export", "--out", "json+compact"];
        flags.extend_from_slice(args);
        let out = run_rscue(dir.path(), &flags);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{args:?}");
    }
    let out = run_rscue(dir.path(), &["vet", "--list", "-l", "kind", "data.jsonl"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for args in [
        &["eval", "--with-context", "data.jsonl"][..],
        &["vet", "--list", "-d", "n", "file.cue", "data.jsonl"],
        &["export", "-l", "missing", "data.jsonl"],
    ] {
        let out = run_rscue(dir.path(), args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn unresolved_struct_comprehensions_block_concrete_data_only() {
    let dir = FixtureDir::new("pending-condition");
    dir.write(
        "main.cue",
        "_guard: bool\nresult: {known: 42, if _guard {extra: 5}}\n",
    );
    for args in [
        &["export", "main.cue"][..],
        &["export", "--out", "yaml", "main.cue"],
        &["export", "--out", "toml", "main.cue"],
        &["vet", "-c", "main.cue"],
        &["eval", "-c", "main.cue"],
    ] {
        let out = run_rscue(dir.path(), args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            err.contains("incomplete") && err.contains("result"),
            "{args:?} {err}"
        );
    }
    for expr in [
        "result.known",
        r#"result["known"]"#,
        "len(result)",
        "[for k, v in result {v}]",
        "[for k, v in result {v}][0]",
    ] {
        let out = run_rscue(dir.path(), &["export", "main.cue", "-e", expr]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && error.contains("incomplete"),
            "{expr} {error}"
        );
    }
    assert!(
        run_rscue(dir.path(), &["eval", "main.cue"])
            .status
            .success()
    );
    assert!(
        run_rscue(dir.path(), &["vet", "-c=false", "main.cue"])
            .status
            .success()
    );
    dir.write("flag.cue", "_guard: false\n");
    let selected = run_rscue(
        dir.path(),
        &["export", "main.cue", "flag.cue", "-e", "result.known"],
    );
    assert!(selected.status.success(), "{:?}", selected.stderr);
    assert_eq!(selected.stdout, b"42\n");
    let resolved = run_rscue(dir.path(), &["export", "main.cue", "flag.cue"]);
    assert!(
        resolved.status.success(),
        "{}",
        String::from_utf8_lossy(&resolved.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&resolved.stdout).unwrap(),
        serde_json::json!({"result":{"known":42}})
    );
}

#[test]
fn command_diagnostics_use_relative_paths_and_expression_offsets() {
    let dir = FixtureDir::new("diagnostic-locations");
    dir.write(
        "pkg/main.cue",
        "package demo\na: 1\n_rscue_eval_expr_0: 5\n",
    );
    for (expr, line, column) in [
        ("missing", 1, 1),
        ("a + missing", 1, 5),
        ("\"λ\" + missing", 1, 8),
        ("a +\n  missing", 2, 3),
    ] {
        let out = run_rscue(dir.path(), &["-C", "pkg", "eval", "-e", expr, "main.cue"]);
        assert!(!out.status.success(), "{expr}");
        let text = String::from_utf8(out.stderr).unwrap();
        assert_eq!(
            text,
            format!("reference \"missing\" not found:\n    --expression:{line}:{column}\n")
        );
    }
    dir.write(
        "pkg/main.cue",
        "package demo\nimport unused \"strings\"\na: 1\n",
    );
    let out = run_rscue(dir.path(), &["-C", "pkg", "export", "."]);
    assert!(!out.status.success());
    assert_eq!(
        out.stderr,
        b"imported and not used: \"strings\" as unused:\n    ./main.cue:2:8\n"
    );
}

#[test]
fn eval_ignore_keeps_errors_in_cue_only() {
    let dir = FixtureDir::new("eval-ignore");
    dir.write("bad.cue", "x: 2 & 3\ny: [1, 2 & 4, 5]\nz: true\n");
    let out = run_rscue(dir.path(), &["eval", "--ignore", "bad.cue"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("x: _|_ // x: conflicting values 3 and 2"),
        "{text}"
    );
    assert!(
        text.contains("_|_, // y.1: conflicting values 4 and 2\n    5,"),
        "{text}"
    );
    assert!(text.ends_with("z: true\n"));

    dir.write("invalid.cue", "x: unknownName\n");
    for args in [
        &["eval", "bad.cue"][..],
        &["eval", "-i", "--out", "json", "bad.cue"],
        &["eval", "-i", "--out", "yaml", "bad.cue"],
        &["eval", "-i", "invalid.cue"],
    ] {
        let out = run_rscue(dir.path(), args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!out.stderr.is_empty(), "{args:?}");
    }
    dir.write("in.cue", "empty: {}\nnested: {other: {}}\n");
    let out = run_rscue(dir.path(), &["eval", "-e", "empty", "in.cue"]);
    assert_eq!(out.stdout, b"\n");
    let out = run_rscue(dir.path(), &["eval", "-e", "nested", "in.cue"]);
    assert_eq!(out.stdout, b"other: {}\n");
}

#[test]
fn conflicts_retain_relevant_declarations_and_reference_sites() {
    let dir = FixtureDir::new("conflict-spans");
    for (input, expected) in [
        (
            "x: 1\nx: 2",
            "x: conflicting values 2 and 1:\n    ./f.cue:1:4\n    ./f.cue:2:4\n",
        ),
        (
            "x: int & >1 & <6 & 7",
            "x: invalid value 7 (out of bound <6):\n    ./f.cue:1:15\n    ./f.cue:1:20\n",
        ),
        (
            "a: 1\nb: 2\nx: {q: a & b}",
            "x.q: conflicting values 2 and 1:\n    ./f.cue:1:4\n    ./f.cue:2:4\n    ./f.cue:3:8\n    ./f.cue:3:12\n",
        ),
        (
            "a: {x: int}\nb: a & {x:\"s\"}",
            "b.x: conflicting values \"s\" and int (mismatched types string and int):\n    ./f.cue:1:8\n    ./f.cue:2:4\n    ./f.cue:2:11\n",
        ),
        (
            "x:[1,2]\nx:[1,3]",
            "x.1: conflicting values 3 and 2:\n    ./f.cue:1:6\n    ./f.cue:2:6\n",
        ),
        (
            "m:[1,2]\nx:m[3]",
            "x: index out of range [3] with length 2:\n    ./f.cue:2:5\n    ./f.cue:1:1\n",
        ),
    ] {
        dir.write("f.cue", input);
        let out = run_rscue(dir.path(), &["eval", "f.cue"]);
        assert!(!out.status.success(), "{input}");
        assert_eq!(String::from_utf8(out.stderr).unwrap(), expected, "{input}");
    }
}

#[test]
fn independent_conflicts_and_choice_failures_keep_their_sources() {
    let dir = FixtureDir::new("choice-errors");
    dir.write("grp.cue", "x:1\nx:2\nx:3\ny:(1|2)&3\n");
    let output = run_rscue(dir.path(), &["eval", "grp.cue"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "\
x: conflicting values 2 and 1:
    ./grp.cue:1:3
    ./grp.cue:2:3
x: conflicting values 3 and 1:
    ./grp.cue:1:3
    ./grp.cue:3:3
y: 2 errors in empty disjunction:
y: conflicting values 1 and 3:
    ./grp.cue:4:4
    ./grp.cue:4:9
y: conflicting values 2 and 3:
    ./grp.cue:4:6
    ./grp.cue:4:9
"
    );
    let output = run_rscue(dir.path(), &["eval", "-i", "grp.cue"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "\
x: _|_ // x: conflicting values 2 and 1 (and 1 more errors)
y: _|_ // y: 2 errors in empty disjunction: (and 2 more errors)
"
    );
}

#[test]
fn selected_fields_and_indices_keep_their_path_and_declaration() {
    let dir = FixtureDir::new("selection-path");
    dir.write(
        "paths.cue",
        "m: { x: { y: 1 & 2 } }\ns: [0, 2 & 3]\na: string\n",
    );
    for (selection, message) in [
        (
            "m.x",
            "m.x.y: conflicting values 2 and 1:\n    ./paths.cue:1:14\n    ./paths.cue:1:18\n",
        ),
        (
            "m[\"x\"]",
            "m.x.y: conflicting values 2 and 1:\n    ./paths.cue:1:14\n    ./paths.cue:1:18\n",
        ),
        (
            "s[1]",
            "s.1: conflicting values 3 and 2:\n    ./paths.cue:2:8\n    ./paths.cue:2:12\n",
        ),
        ("a", "a: incomplete value string:\n    ./paths.cue:3:4\n"),
    ] {
        let out = run_rscue(dir.path(), &["export", "-e", selection, "paths.cue"]);
        assert!(!out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stderr), message, "{selection}");
    }
    let out = run_rscue(dir.path(), &["eval", "-i", "-e", "s[1]", "paths.cue"]);
    assert!(out.status.success());
    assert_eq!(out.stdout, b"_|_ // s.1: conflicting values 3 and 2\n");
}

#[test]
fn expressions_infer_unique_builtins_after_resolving_fields() {
    let dir = FixtureDir::new("implicit-imports");
    dir.write("a.cue", "x: [1, 2]\njson: {Marshal: \"local\"}\n");
    for (expr, want) in [
        ("json.Marshal", "\"local\"\n"),
        ("bits.Len(9)", "4\n"),
        ("list.Sum(x)", "3\n"),
        ("file.Read.$id", "\"tool/file.Read\"\n"),
        (r#"({list: {Sum: 2}, y: list.Sum}).y"#, "2\n"),
    ] {
        let result = run_rscue(dir.path(), &["export", "-e", expr, "a.cue"]);
        assert!(result.status.success(), "{expr}: {result:?}");
        assert_eq!(result.stdout, want.as_bytes(), "{expr}");
    }
    let yaml = run_rscue(
        dir.path(),
        &[
            "export",
            "--out",
            "text",
            "-e",
            "yaml.MarshalStream(x)",
            "a.cue",
        ],
    );
    assert_eq!(yaml.stdout, b"1\n---\n2\n\n", "{yaml:?}");

    // Inference is scoped to the expression, even with the same name in a file.
    dir.write("bad.cue", "x: list.Sum([1, 2])\n");
    let bad = run_rscue(dir.path(), &["export", "-e", "list.Sum([4])", "bad.cue"]);
    assert!(!bad.status.success(), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("reference \"list\" not found"));
}

#[test]
fn eval_retains_only_visible_validator_imports_in_use_order() {
    let dir = FixtureDir::new("eval-imports");
    dir.write(
        "a.cue",
        r#"import (
    "encoding/json"
    "list"
    "struct"
    "strings"
)
a: list.MinItems(1)
b: strings.MinRunes(1)
c: "struct.MaxFields(3)"
d: json.Valid
e: struct.MinFields(1) & {x: 1}
f: list.MaxItems(5)
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "a.cue"]);
    assert!(out.status.success(), "{out:?}");
    let text = std::str::from_utf8(&out.stdout).unwrap();
    assert!(
        text.starts_with("import (\n    \"list\"\n    \"strings\"\n    \"encoding/json\"\n)\n\n"),
        "{text}"
    );
    assert!(text.contains("d: json.Valid()"), "{text}");
    dir.write("b.cue", text);
    let again = run_rscue(dir.path(), &["eval", "b.cue"]);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(out.stdout, again.stdout);
}

#[test]
fn partial_constraints_stay_readable_without_passing_concrete_validation() {
    let dir = FixtureDir::new("partial-constraints");
    let cases = [
        (
            "import \"list\"\nx: list.MinItems(1) & [...int]",
            "x: list.MinItems(1) & [...int]",
            "[1]",
            "[true]",
        ),
        (
            "import \"struct\"\nx: struct.MinFields(2) & {x!: 4, ...}",
            "x: struct.MinFields(2) & {\n    x!: 4\n    ...\n}",
            "{x: 4, y: 2}",
            "{x: 5, y: 2}",
        ),
        (
            "x: matchN(1, [{a!: int}]) & {}",
            "x: matchN(1, [{a!: int}]) & {}",
            "{a: 3}",
            "{a: false}",
        ),
        (
            "x: matchIf({a!: int}, {n!: string}, {b!: bool}) & {}",
            "x: matchIf({a!: int}, {n!: string}, {b!: bool}) & {}",
            "{b: true}",
            "{b: \"s\"}",
        ),
    ];
    for (src, want, good, bad) in cases {
        dir.write("schema.cue", src);
        let partial = run_rscue(dir.path(), &["eval", "schema.cue"]);
        assert!(partial.status.success(), "{src}: {partial:?}");
        let text = std::str::from_utf8(&partial.stdout).unwrap();
        assert!(text.trim_end().ends_with(want), "{src}: {text}");
        for args in [
            &["export", "schema.cue"][..],
            &["vet", "-c", "schema.cue"],
            &["eval", "-c", "schema.cue"],
        ] {
            let out = run_rscue(dir.path(), args);
            assert!(!out.status.success(), "{src} {args:?}: {out:?}");
        }
        for (extra, ok) in [(good, true), (bad, false)] {
            dir.write("again.cue", &format!("{text}\nx: {extra}\n"));
            let again = run_rscue(dir.path(), &["export", "again.cue"]);
            assert_eq!(again.status.success(), ok, "{src} {extra}: {again:?}");
        }
    }

    dir.write("list.cue", "a: [1, ...int]\nb: [...string]\n");
    let out = run_rscue(dir.path(), &["eval", "list.cue"]);
    assert_eq!(out.stdout, b"a: [1]\nb: []\n", "{out:?}");
    dir.write("func.cue", "import \"encoding/json\"\nx: json.Marshal\n");
    let out = run_rscue(dir.path(), &["eval", "func.cue"]);
    assert_eq!(
        out.stdout, b"import \"encoding/json\"\n\nx: json.Marshal\n",
        "{out:?}"
    );
    assert!(
        !run_rscue(dir.path(), &["export", "func.cue"])
            .status
            .success()
    );
}

#[test]
fn standalone_expressions_follow_the_module_dialect_and_lexical_scope() {
    let dir = FixtureDir::new("selector-dialect");
    dir.write(
        "cue.mod/module.cue",
        "module: \"example.org/app\"\nlanguage: version: \"v0.17.0\"\n",
    );
    dir.write(
        "a.cue",
        "@experiment(aliasv2)\npackage app\nx: 1\ny: self.x\n",
    );
    let from_source = run_rscue(dir.path(), &["export", "-e", "y", "a.cue"]);
    assert!(from_source.status.success(), "{from_source:?}");
    assert_eq!(from_source.stdout, b"1\n");

    // A source file's opt-in does not enable the feature on the command line.
    for (expr, feature, col) in [
        ("self.x", "aliasv2", 1),
        ("__self.x", "aliasv2", 1),
        ("[x...][0]", "explicitopen", 3),
    ] {
        let out = run_rscue(dir.path(), &["export", "-e", expr, "a.cue"]);
        assert!(!out.status.success(), "{expr}");
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(
            message.contains(&format!("@experiment({feature})")),
            "{message}"
        );
        assert!(
            message.contains(&format!("--expression:1:{col}")),
            "{message}"
        );
    }

    dir.write("a.cue", "package app\nx: 1\ny: self.x\n");
    let legacy = run_rscue(dir.path(), &["export", "a.cue"]);
    assert!(!legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("./a.cue:3:4"));

    dir.write("a.cue", "package app\nself: {x: 2}\ny: self.x\n");
    let local = run_rscue(dir.path(), &["export", "-e", "self.x", "a.cue"]);
    assert!(local.status.success(), "{local:?}");
    assert_eq!(local.stdout, b"2\n");

    dir.write(
        "cue.mod/module.cue",
        "module: \"example.org/app\"\nlanguage: version: \"v0.18.0\"\n",
    );
    dir.write("a.cue", "package app\nx: 1\ny: self.x\n");
    let modern = run_rscue(dir.path(), &["export", "-e", "self.y", "a.cue"]);
    assert!(modern.status.success(), "{modern:?}");
    assert_eq!(modern.stdout, b"1\n");
    for (expr, location) in [("[A=0]", "1:3"), ("x: 3", "1:2"), ("x\ny", "2:1")] {
        let out = run_rscue(dir.path(), &["export", "-e", expr, "a.cue"]);
        assert!(!out.status.success(), "{expr}");
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(
            message.contains(&format!("--expression:{location}")),
            "{message}"
        );
        assert!(!message.contains("_rscue_eval_expr_"), "{message}");
    }
}

#[test]
fn selecting_the_package_does_not_select_the_expression_itself() {
    let dir = FixtureDir::new("select-package");
    dir.write("a.cue", "package app\na: 1\nif true {after: 2}\n");
    let out = run_rscue(
        dir.path(),
        &[
            "export",
            "-e",
            "self",
            "-e",
            "self & {more: 3}",
            "-e",
            "self.a",
            "a.cue",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let objects = serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        objects,
        [
            serde_json::json!({"a":1,"after":2}),
            serde_json::json!({"a":1,"after":2,"more":3}),
            serde_json::json!(1),
        ]
    );
    let all = run_rscue(dir.path(), &["eval", "-a", "-e", "__self", "a.cue"]);
    assert!(all.status.success(), "{all:?}");
    assert!(!String::from_utf8_lossy(&all.stdout).contains("_rscue_eval_expr_"));
}

#[test]
fn selecting_one_field_ignores_unrelated_sibling_failures() {
    // Upstream issue 3930. Go CUE v0.18.0 still evaluates x._b when
    // selecting x.a. Demand-driven selection can answer both paths.
    let dir = FixtureDir::new("selector-errors");
    dir.write(
        "a.cue",
        "a: 123\n_b: int & \"foo\"\nx: {a: 123, _b: int & \"foo\"}\n",
    );
    for expr in ["a", "x.a"] {
        let out = run_rscue(dir.path(), &["export", "-e", expr, "a.cue"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"123\n");
    }
    for expr in ["_b", "x._b", "x", "self"] {
        let out = run_rscue(dir.path(), &["export", "-e", expr, "a.cue"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("conflicting values"));
    }
}

#[test]
fn yaml_input_preserves_missing_documents_nulls_and_their_indexes() {
    let dir = FixtureDir::new("empty-yaml");
    dir.write("empty.yaml", "# no document\n");
    dir.write("data.yaml", "kind: deployment\n");
    dir.write("explicit.yaml", "---\n# no fields\n");
    dir.write("input.yaml", "kind: Job\n---\nnull\n---\nkind: Service\n");
    for inputs in [["empty.yaml", "data.yaml"], ["data.yaml", "empty.yaml"]] {
        let result = run_rscue(dir.path(), &["export", inputs[0], inputs[1]]);
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
            serde_json::json!({"kind":"deployment"})
        );
    }
    let marker = run_rscue(dir.path(), &["export", "data.yaml", "explicit.yaml"]);
    assert!(!marker.status.success());
    let heading = run_rscue(dir.path(), &["import", "-o", "-", "explicit.yaml"]);
    assert_eq!(heading.stdout, b"// no fields\nnull\n");
    let indexed = run_rscue(
        dir.path(),
        &[
            "export",
            "--with-context",
            "-l",
            r#""row\(index)-of-\(recordCount)""#,
            "-l",
            "data.kind",
            "input.yaml",
        ],
    );
    assert!(indexed.status.success(), "{:?}", indexed.stderr);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&indexed.stdout).unwrap(),
        serde_json::json!({
            "row0-of-3": {"Job": {"kind":"Job"}},
            "row2-of-3": {"Service": {"kind":"Service"}}
        })
    );
    let skipped = run_rscue(
        dir.path(),
        &["export", "--list", "-l", "kind", "explicit.yaml"],
    );
    assert_eq!(skipped.stdout, b"[]\n");
    let missing = run_rscue(dir.path(), &["export", "-l", "typo", "input.yaml"]);
    assert!(!missing.status.success());
}

#[test]
fn selected_schema_keeps_records_independent_and_reports_the_input_key() {
    let dir = FixtureDir::new("selected-rows");
    dir.write("schema.cue", "package example\n#Row: {x: int, y: x + 1}\n");
    dir.write("rows.jsonl", "{\"x\":1}\n{\"x\":3}\n");
    dir.write("bad.json", "{\"x\":3,\"w\":7}\n");
    let run = |cmd, path| run_rscue(dir.path(), &[cmd, "schema.cue", "-d", "#Row", path]);
    let eval = run("eval", "rows.jsonl");
    assert!(eval.status.success());
    assert_eq!(eval.stdout, b"x: 1\ny: 2\n// ---\nx: 3\ny: 4\n");
    let export = run("export", "rows.jsonl");
    assert!(export.status.success());
    assert_eq!(
        export.stdout,
        b"{\n    \"x\": 1,\n    \"y\": 2\n}\n{\n    \"x\": 3,\n    \"y\": 4\n}\n"
    );
    for cmd in ["eval", "export", "vet"] {
        let bad = run(cmd, "bad.json");
        assert!(!bad.status.success());
        assert_eq!(bad.stderr, b"w: field not allowed:\n    ./bad.json:1:9\n");
        let no_data = run_rscue(dir.path(), &[cmd, "schema.cue", "-d", "#Row"]);
        assert!(!no_data.status.success());
        assert_eq!(
            no_data.stderr,
            b"-d/--schema flag requires non-CUE input files\n"
        );
    }
}

#[test]
fn rejects_invalid_tag_sites_before_pruning_selectors() {
    let dir = FixtureDir::new("tag-sites");
    dir.write(
        "main.cue",
        r#"package app
good: 1
opt?: {build: string @tag(env)}
req!: string @tag(env)
pattern: [string]: my: string @tag(env)
list: [{x: string @tag(env)}]
if true {name: string @tag(env)}
("dynamic"): string @tag(env)
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "-e", "good", "main.cue"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        stderr
            .matches("@tag not allowed within field constraint")
            .count(),
        4,
        "{stderr}"
    );
    assert!(
        stderr.contains("@tag not allowed within lists:"),
        "{stderr}"
    );
    assert!(
        stderr.contains("@tag not allowed within comprehension:"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("./main.cue:").count(), 6);
    dir.write(
        "main.cue",
        "a: string @tag(no-key)\nb: string @tag(b,type=bytes)\nc: string @tag(c,short=abc=def)\n",
    );
    let out = run_rscue(dir.path(), &["vet", "main.cue"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    for issue in [
        r#"invalid identifier "no-key""#,
        r#"invalid type "bytes""#,
        r#"invalid shorthand "abc=def""#,
    ] {
        assert!(stderr.contains(issue), "{stderr}");
    }
}

#[test]
fn tag_variables_are_typed_shared_and_overridable() {
    let dir = FixtureDir::new("tag-variables");
    dir.write(
        "vars.cue",
        r#"package app
now: string @tag(first,var=now)
also: string @tag(other,var=now)
number: int @tag(n,var=rand)
again: int @tag(again,var=rand)
arch: string @tag(cpu,var=arch)
env: string @tag("env",var=unknown)
result: [now==also, number==again, number>=0, env, arch]
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "-T", "-e", "result", "vars.cue"]);
    assert!(!out.status.success());
    assert_eq!(out.stderr, b"tag variable 'unknown' not found\n");
    let out = run_rscue(
        dir.path(),
        &[
            "export",
            "-T",
            "-t",
            "env=local",
            "-e",
            "result",
            "vars.cue",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value[0], true);
    assert_eq!(value[1], true);
    assert_eq!(value[2], true);
    assert_eq!(value[3], "local");
    if cfg!(target_arch = "x86_64") {
        assert_eq!(value[4], "amd64");
    }
}

#[test]
fn tag_types_are_checked_before_selection_and_repeated_assignments_unify() {
    let dir = FixtureDir::new("typed-tags");
    dir.write(
        "flags.cue",
        "ok: 1\nflag: bool @tag(debug,type=bool)\ncount: int @tag(n,type=int)\n",
    );
    for (tag, expected) in [
        (
            "debug=perhaps",
            r#"invalid boolean "perhaps" for injection tag "debug""#,
        ),
        (
            "n=003",
            r#"invalid number for injection tag "n": illegal integer number "003""#,
        ),
        ("n=1.0", r#"invalid int "1.0" for injection tag "n""#),
    ] {
        let out = run_rscue(dir.path(), &["eval", "-t", tag, "-e", "ok", "flags.cue"]);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim_end(), expected);
    }
    for (other, ok) in [("debug=1", true), ("debug=0", false)] {
        let out = run_rscue(
            dir.path(),
            &[
                "export",
                "-t",
                "debug=true",
                "-t",
                other,
                "-e",
                "flag",
                "flags.cue",
            ],
        );
        assert_eq!(out.status.success(), ok, "{out:?}");
        if ok {
            assert_eq!(out.stdout, b"true\n");
        } else {
            assert!(String::from_utf8_lossy(&out.stderr).contains("conflicting values"));
        }
    }
}

#[test]
fn tag_variables_are_sampled_once_per_program() {
    let dir = FixtureDir::new("tag-program");
    let assert_shared = |args: &[&str], expected: usize| {
        let out = run_rscue(dir.path(), args);
        assert!(out.status.success(), "{out:?}");
        let json = std::str::from_utf8(&out.stdout).unwrap();
        let samples: Vec<u128> = json
            .lines()
            .filter_map(|line| line.trim().strip_prefix("\"r\": "))
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(samples.len(), expected, "{json}");
        assert!(samples.iter().all(|&n| n == samples[0]), "{json}");
    };
    for n in 1..=6 {
        dir.write(
            &format!("tree/p{n}/file.cue"),
            "package p\nr: int @tag(random,var=rand)\n",
        );
    }
    assert_shared(&["export", "-T", "./tree/..."], 6);
    dir.write(
        "schema.cue",
        "#Row: {x: int, r: int @tag(random,var=rand)}\n",
    );
    dir.write("rows.jsonl", "{\"x\":1}\n{\"x\":2}\n");
    assert_shared(
        &["export", "-T", "-d", "#Row", "schema.cue", "rows.jsonl"],
        2,
    );
}

#[test]
fn incomplete_calls_keep_constraints_imports_and_selection_bindings() {
    let dir = FixtureDir::new("partial-call");
    dir.write(
        "call.cue",
        r#"import p "path"
x: string
v: p.Base( x )
v: "next"
n: len(x) + 1
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "call.cue"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("import \"path\"\n"), "{text}");
    assert!(text.contains("path.Base(x) & \"next\""), "{text}");
    assert!(text.contains("len(x) + 1"), "{text}");
    for (path, ok) in [("a/next", true), ("a/no", false)] {
        dir.write("roundtrip.cue", &format!("{text}\nx: \"{path}\"\n"));
        let out = run_rscue(dir.path(), &["export", "roundtrip.cue"]);
        assert_eq!(out.status.success(), ok, "{out:?}");
    }
    for (field, expr) in [("v", "path.Base(X) & \"next\""), ("n", "len(X) + 1")] {
        let args = ["eval", "-e", field, "call.cue"];
        let out = run_rscue(dir.path(), &args);
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(expr), "{text}");
        assert!(text.contains("//cue:path: x\nlet X = string"), "{text}");
        dir.write("selected.cue", &text);
        let out = run_rscue(dir.path(), &["eval", "selected.cue"]);
        assert!(out.status.success(), "{text}: {out:?}");
        assert!(
            !run_rscue(dir.path(), &["export", "-e", field, "call.cue"])
                .status
                .success()
        );
    }
}

#[test]
fn partial_selections_keep_local_lets_distinct_and_share_dependencies() {
    let dir = FixtureDir::new("partial-scopes");
    for (src, expected) in [
        ("let a = string\nv: len(a)", "len(string)"),
        ("x: int\nv: x+x", "X + X"),
        ("x: int\nX: int\nv: x+X", "X + X_1"),
        ("#X: string\nv: len(#X)", "let X = {#x: string}"),
        ("s: string\nt: len(s)\nv: t+1", "let T = len(S)"),
        ("s: string\nlet t = len(s)\nv: t+1", "let T = len(S)"),
    ] {
        dir.write("input.cue", src);
        let out = run_rscue(dir.path(), &["eval", "-e", "v", "input.cue"]);
        assert!(out.status.success(), "{src}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(expected), "{src}: {text}");
        assert!(text.matches("let X = ").count() <= 1, "{text}");
        dir.write("again.cue", &text);
        let again = run_rscue(dir.path(), &["eval", "again.cue"]);
        assert!(again.status.success(), "{src}: {text}: {again:?}");
    }
}

#[test]
fn selection_conflicts_follow_references_but_incompleteness_uses_the_requested_path() {
    let dir = FixtureDir::new("shared-path");
    dir.write(
        "input.cue",
        r#"x: {a: int & "bad", b: string}
y: x
z: y
w: x & {}
m: {n: x, o: n}
"#,
    );
    for (selected, prefix) in [
        ("z", "x.a:"),
        ("y.a", "x.a:"),
        ("m.o", "x.a:"),
        ("w", "w.a:"),
    ] {
        let out = run_rscue(dir.path(), &["eval", "-e", selected, "input.cue"]);
        assert!(!out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.starts_with(prefix), "{selected}: {stderr}");
    }
    let out = run_rscue(dir.path(), &["eval", "-i", "-c", "-e", "z", "input.cue"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("// x.a: conflicting values"), "{text}");
    assert!(text.contains("// z.b: incomplete value string"), "{text}");
}

#[test]
fn an_embedded_refinement_keeps_the_imported_definition_boundaries() {
    let dir = FixtureDir::new("refinement");
    dir.write(
        "cue.mod/module.cue",
        "module: \"example.org/shop\"\nlanguage: version: \"v0.18.0\"\n",
    );
    dir.write(
        "api/base.cue",
        r#"package api
#Base: {revision: 2, metadata: {id: 7}, labels: {type: "t", ...}, value: _}
"#,
    );
    for refinement in [
        "#Spec: api.#Base & {metadata: {}, labels: {}, value: {}}",
        "#Spec: {metadata: {}, labels: {}, value: {}}\n#Spec: api.#Base",
    ] {
        let check = |extra: &str| {
            dir.write("spec.cue", &format!(
                "import \"example.org/shop/api\"\n{refinement}\nresult: {{#Spec}} & {{labels: {{x: 1}}, {extra}}}\n"
            ));
            run_rscue(dir.path(), &["export", "spec.cue", "-e", "result"])
        };
        let out = check("");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
            serde_json::json!({
                "revision": 2, "metadata": {"id": 7}, "labels": {"type": "t", "x": 1}, "value": {}
            })
        );
        for extra in ["bad: 1", "metadata: {bad: 1}", "value: {bad: 1}"] {
            let out = check(extra);
            assert!(!out.status.success(), "{refinement}: {extra}");
            let message = String::from_utf8_lossy(&out.stderr);
            assert!(message.contains("bad: field not allowed"), "{message}");
            assert!(!message.contains("id: field not allowed"), "{message}");
        }
    }
}

#[test]
fn closing_builtins_require_explicitopen_in_legacy_modules() {
    let dir = FixtureDir::new("builtin-dialect");
    dir.write(
        "cue.mod/module.cue",
        "module: \"example.org/app\"\nlanguage: version: \"v0.17.0\"\n",
    );
    for name in ["__closeAll", "__reclose"] {
        dir.write("app.cue", &format!("package app\nx: {name}({{a: 1}})\n"));
        let out = run_rscue(dir.path(), &["eval", "app.cue"]);
        assert!(!out.status.success(), "{name}");
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(
            message.contains(&format!(
                "{name} may only be used when explicitopen is enabled"
            )),
            "{message}"
        );
        dir.write(
            "app.cue",
            &format!("@experiment(explicitopen)\npackage app\nx: {name}({{a: 1}})\n"),
        );
        let out = run_rscue(dir.path(), &["export", "app.cue"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
            serde_json::json!({"x":{"a":1}})
        );
    }
}

#[test]
fn package_selection_uses_active_files_and_explicit_local_target() {
    let dir = FixtureDir::new("selected-package");
    dir.write(
        "cue.mod/module.cue",
        "module: \"mod.com@v0\"\nlanguage: version: \"v0.18.0\"\n",
    );
    dir.write("x/a.cue", "@if(active)\npackage x\nx: 1\n");
    dir.write("x/b.cue", "package y\ny: 2\n");
    dir.write("x/c.cue", "@ignore()\npackage z\nz: 3\n");
    dir.write("other/a.cue", "@if(disabled)\npackage other\n");

    for path in ["./x", "./x/", "./..."] {
        let out = run_rscue(dir.path(), &["eval", path]);
        assert!(out.status.success(), "{path}: {out:?}");
        assert_eq!(out.stdout, b"y: 2\n");
    }
    for path in ["./x", "./x/", "mod.com/x/"] {
        let out = run_rscue(dir.path(), &["eval", "-t", "active", path]);
        assert!(out.status.success(), "{path}: {out:?}");
        assert_eq!(out.stdout, b"x: 1\n");
    }
    for (path, target) in [
        (dir.path().join("x"), "."),
        (dir.path().to_owned(), "./..."),
    ] {
        let out = run_rscue(&path, &["eval", "-t", "active", target]);
        assert!(!out.status.success());
        assert_eq!(
            out.stderr,
            b"found packages \"x\" (a.cue) and \"y\" (b.cue) in \"x\"\n"
        );
    }
}

#[test]
fn excluded_files_explain_why_a_direct_target_was_skipped() {
    let dir = FixtureDir::new("excluded-files");
    dir.write("x/a.cue", "@if(active)\npackage x\n");
    dir.write("x/b.cue", "@ignore()\npackage x\n");
    dir.write("x/c_tool.cue", "package x\n");
    let out = run_rscue(dir.path(), &["eval", "./x"]);
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        concat!(
            "build constraints exclude all CUE files in ./x:\n",
            "    ./x/a.cue: @if(active) did not match\n",
            "    ./x/b.cue: @ignore() attribute found\n",
            "    ./x/c_tool.cue: _tool.cue files excluded in non-cmd mode\n",
        )
    );
}

#[test]
fn explicit_files_have_stable_comprehension_order_across_directories() {
    let dir = FixtureDir::new("sorted-files");
    dir.write("a.cue", "files: a: 1\nflat: [for k, _ in files {k}]\n");
    dir.write("z.cue", "files: z: 1\n");
    dir.write("x/b.cue", "files: b: 1\n");
    dir.write("x-y/c.cue", "files: c: 1\n");
    dir.write("x/y/d.cue", "files: d: 1\n");
    let mut files = ["a.cue", "x/b.cue", "x/y/d.cue", "x-y/c.cue", "z.cue"];
    for _ in 0..2 {
        let mut args = vec!["export", "-e", "flat"];
        args.extend(files);
        let out = run_rscue(dir.path(), &args);
        assert!(out.status.success(), "{out:?}");
        let list: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(list, ["a", "z", "c", "b", "d"]);
        files.reverse();
    }
}

#[test]
fn yaml_tags_follow_declarations_and_map_entries() {
    let dir = FixtureDir::new("yaml-tags");
    dir.write(
        "tags.cue",
        r##"import "encoding/yaml"
value: {
    @yaml(,tag="!Stack")
    name: "service" @yaml(,tag="!Name")
    ref: {"Vpc", @yaml(,tag="!Ref")}
    ports: [80, 443] @yaml(,tag="!Ports")
    block: { key: "a" } @yaml(,tag="!Map")
    seq: [{@yaml(,tag="!Nested"), key: true}, {"entry", @yaml(,tag="!Item")}]
    attr: {"data", @yaml(,tag="!Inner")} @yaml(,tag="!Outer")
    empty: {} @yaml(,tag="!Empty")
    raw: 'hi' @yaml(,tag="!Encoded")
}
asText: yaml.Marshal(value)
scalar: yaml.Marshal(value.ref)
stream: yaml.MarshalStream([value, value.ref])
"##,
    );
    let expected = r#"!Stack
name: !Name service
ref: !Ref Vpc
ports: !Ports
  - 80
  - 443
block: !Map
  key: a
seq:
  - !Nested
    key: true
  - !Item entry
attr: !Outer data
empty: !Empty {}
raw: !Encoded aGk=
"#;
    for (expression, stream) in [
        ("value", expected),
        ("value.name", "service\n"),
        ("value.ref", "!Ref Vpc\n"),
        ("value.attr", "!Inner data\n"),
        ("value.seq[0]", "!Nested\nkey: true\n"),
        ("value.seq[1]", "!Item entry\n"),
    ] {
        let out = run_rscue(
            dir.path(),
            &["export", "--out", "yaml", "-e", expression, "tags.cue"],
        );
        assert!(
            out.status.success(),
            "{expression}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            stream,
            "{expression}"
        );
    }
    let out = run_rscue(dir.path(), &["export", "tags.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["value"]["ports"], serde_json::json!([80, 443]));
    assert_eq!(data["value"]["ref"], "Vpc");
    assert_eq!(data["asText"], expected);
    assert_eq!(data["scalar"], "Vpc\n");
    assert_eq!(data["stream"], format!("{expected}---\n!Ref Vpc\n"));
}

#[test]
fn yaml_tag_arguments_and_conflicts_are_scoped_to_yaml_export() {
    let dir = FixtureDir::new("yaml-tag-arguments");
    for (source, expected) in [
        ("@yaml(,tag=\"!Doc\")\nx: 1\n", "!Doc\nx: 1\n"),
        ("@yaml(,tag=\"!Doc\")\n[1]\n", "!Doc\n- 1\n"),
        ("@yaml(,tag=\"!Doc\")\npackage p\nx: 1\n", "x: 1\n"),
        ("package p\n@yaml(,tag=\"!Doc\")\nx: 1\n", "!Doc\nx: 1\n"),
    ] {
        dir.write("doc.cue", source);
        let out = run_rscue(dir.path(), &["export", "--out", "yaml", "doc.cue"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
    dir.write(
        "uri.cue",
        r##"
local: "a" @yaml(,tag=#"!é x![]"#)
global: "b" @yaml(,tag="tag:example.org,2026:name")
encoded: "c" @yaml(,tag="!foo\n%#")
reserved: "d" @yaml(tag="!positional")
first: "e" @yaml(,tag="!first",tag="!later")
repeat: true @yaml(,tag="!same") @yaml(,tag="!same")
implicit: "123" @yaml(,tag="!!str")
quoted: 45 @yaml(,tag="!!str")
"##,
    );
    let out = run_rscue(dir.path(), &["export", "--out", "yaml", "uri.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        concat!(
            "local: !%C3%A9%20x%21[] a\n",
            "global: !<tag:example.org,2026:name> b\n",
            "encoded: !foo%0A%25%23 c\n",
            "reserved: d\n",
            "first: !first e\n",
            "repeat: !same true\n",
            "implicit: \"123\"\n",
            "quoted: \"45\"\n",
        )
    );
    dir.write(
        "bad.cue",
        "x: \"foo\" @yaml(,tag=\"!one\") @yaml(,tag=\"!two\")\n",
    );
    let out = run_rscue(dir.path(), &["export", "--out", "yaml", "bad.cue"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "yaml: conflicting tags \"!one\" and \"!two\":\n    ./bad.cue:1:29\n"
    );
    let out = run_rscue(dir.path(), &["export", "bad.cue"]);
    assert!(out.status.success());
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["x"], "foo");
}

#[test]
fn yaml_strings_resembling_timestamps_and_merge_keys_are_unambiguous() {
    use rscue_core::{MaterializedStruct, MaterializedValue, ValueView};
    use rscue_export::{Exporter, YamlExporter};
    use rscue_stdlib::yaml::{marshal_yaml, unmarshal_yaml};

    let value = MaterializedValue::Struct(
        MaterializedStruct::new()
            .with_field("<<", MaterializedValue::string("<<"))
            .with_field("date", MaterializedValue::string("2025-05-01"))
            .with_field("time", MaterializedValue::string("2026-12-13T12:34:56Z"))
            .with_field("short", MaterializedValue::string("2026-1-2"))
            .with_field("f", MaterializedValue::string("t")),
    );
    // CUE v0.18.0 keeps these values as strings for readers that
    // support implicit merge keys, dates or YAML 1.1 booleans.
    let expected = concat!(
        "\"<<\": \"<<\"\n",
        "date: \"2025-05-01\"\n",
        "time: \"2026-12-13T12:34:56Z\"\n",
        "short: \"2026-1-2\"\n",
        "\"f\": \"t\"\n",
    );
    for encoded in [
        YamlExporter::default().export_to_string(&value).unwrap(),
        marshal_yaml(&value).unwrap(),
    ] {
        assert_eq!(encoded, expected);
        let roundtrip = unmarshal_yaml(encoded.as_bytes()).unwrap();
        for key in ["<<", "date", "time", "short", "f"] {
            assert_eq!(
                roundtrip.lookup_field(key).and_then(|v| v.as_str()),
                value.lookup_field(key).unwrap().as_str()
            );
        }
    }
}

#[test]
fn e2e_deep_concrete_chains_survive_diagnostics_and_streaming_export() {
    use std::fmt::Write;

    // A single level of declarations can produce thousands of nested
    // containers. The CLI visits them on the caller's stack, after the
    // evaluator's scoped worker has exited.
    const DEPTH: usize = 2000;
    let dir = FixtureDir::new("deep");
    let mut source = String::from("package deep\n");
    for i in (1..=DEPTH).rev() {
        writeln!(source, "n{i}: {{id: {i}, deps: [n{}]}}", i - 1).unwrap();
    }
    source.push_str("n0: {id: 0}\n");
    dir.write("deep.cue", &source);
    let vet = run_rscue(dir.path(), &["vet", "-c", "deep.cue"]);
    assert!(
        vet.status.success(),
        "{}",
        String::from_utf8_lossy(&vet.stderr)
    );
    let name = format!("n{DEPTH}");
    let output = run_rscue(
        dir.path(),
        &["export", "-e", &name, "--out", "json+compact", "deep.cue"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut result = std::str::from_utf8(&output.stdout).unwrap().trim();
    for i in (1..=DEPTH).rev() {
        let prefix = format!("{{\"id\":{i},\"deps\":[");
        result = result
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix("]}")
            .unwrap();
    }
    assert_eq!(result, r#"{"id":0}"#);
}

#[test]
fn eval_aligns_attributes_after_annotated_values_only() {
    let dir = FixtureDir::new("eval-attr-layout");
    dir.write(
        "in.cue",
        r#"a: 11 @tag1(hello)
bbbb: "日右é" @b()
c: [1, 2] @c()
d: 33322222222
e: true @e() @other()
f: x: "ok" @f()
"#,
    );
    let out = run_rscue(dir.path(), &["eval", "-A", "in.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        r#"a:    11     @tag1(hello)
bbbb: "日右é"  @b()
c:    [1, 2] @c()
d:    33322222222
e:    true   @e() @other()
f: x: "ok" @f()
"#
    );
}

#[test]
fn vet_checks_nested_list_values_and_keeps_each_validator_location() {
    let dir = FixtureDir::new("contains");
    dir.write(
        "file.cue",
        r#"import "list"
x: list.Contains([3,4])
x: list.Contains([1,2])
x: [[1,8]]
y: [{id:1}] & list.Contains({id:2})
good: [{id:1}] & list.Contains({id:1.0})
"#,
    );
    let out = run_rscue(dir.path(), &["vet", "-c=false", "file.cue"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        stderr.matches("does not satisfy list.Contains").count(),
        3,
        "{stderr}"
    );
    let mut prev = 0;
    for part in [
        "list.Contains([3,4])",
        "file.cue:2:4",
        "list.Contains([1,2])",
        "file.cue:3:4",
        "list.Contains({id:2})",
    ] {
        let pos = stderr
            .find(part)
            .unwrap_or_else(|| panic!("missing {part} in {stderr}"));
        assert!(pos > prev, "{stderr}");
        prev = pos;
    }
    assert!(!stderr.contains("good:"), "{stderr}");
}

#[test]
fn unique_items_defers_open_duplicates_and_rechecks_after_refinement() {
    let dir = FixtureDir::new("unique-items");
    dir.write(
        "pending.cue",
        r#"import "list"
v: [{x:1}, {x:1}] & list.UniqueItems()
w: [[1], [1]] & list.UniqueItems()
z: [{x:1},{x:1},[1],[1]] & list.UniqueItems()
"#,
    );
    let schema = run_rscue(dir.path(), &["vet", "-c=false", "pending.cue"]);
    assert!(
        schema.status.success(),
        "{}",
        String::from_utf8_lossy(&schema.stderr)
    );
    let concrete = run_rscue(dir.path(), &["vet", "-c", "pending.cue"]);
    assert!(!concrete.status.success());
    let message = String::from_utf8(concrete.stderr).unwrap();
    assert_eq!(message.matches("list.UniqueItems").count(), 3, "{message}");
    assert!(
        message.contains("equal values at position 2 and 3"),
        "{message}"
    );
    dir.write(
        "refined.cue",
        r#"import "list"
_pair: [{x:1,...}, {x:1,...}] & list.UniqueItems()
v: _pair & [{y:2}, {}]
#Pair: [int, int] & list.UniqueItems()
w: #Pair & [1, 2]
"#,
    );
    let out = run_rscue(dir.path(), &["export", "refined.cue"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"v":[{"x":1, "y":2},{"x":1}], "w":[1, 2]})
    );
}

#[test]
fn unique_items_reports_first_definite_pair_even_after_symbolic_values() {
    let dir = FixtureDir::new("unique-fixed");
    dir.write(
        "fixed.cue",
        r#"import "list"
#L: [1]
a: [{x:1}, {x:1}, 1, 1] & list.UniqueItems()
b: [int, 0, 0] & list.UniqueItems()
c: [{x:1}, close({x:1})] & list.UniqueItems()
d: [#L, #L] & list.UniqueItems()
e: [0, 1, 2, 3, 4, 5, 6, 7, 1, 0.0] & list.UniqueItems()
f: [close({x:1}), {x:1}] & list.UniqueItems()
g: [close({x:1,...}), close({x:1,...})] & list.UniqueItems()
"#,
    );
    let result = run_rscue(dir.path(), &["vet", "-c=false", "fixed.cue"]);
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    let failures: Vec<_> = stderr
        .lines()
        .filter(|s| s.contains("list.UniqueItems"))
        .collect();
    assert_eq!(failures.len(), 6, "{stderr}");
    for (field, pair) in [
        ("a:", "2 and 3"),
        ("b:", "1 and 2"),
        ("c:", "0 and 1"),
        ("d:", "0 and 1"),
        ("e:", "0 and 9"),
        ("g:", "0 and 1"),
    ] {
        assert!(
            failures
                .iter()
                .any(|line| line.starts_with(field) && line.contains(&format!("position {pair}"))),
            "{stderr}"
        );
    }
}

#[test]
fn unique_items_predicate_compares_current_values_and_schemas() {
    let dir = FixtureDir::new("unique-predicates");
    dir.write(
        "predicates.cue",
        r#"import "list"
v: [
    list.UniqueItems([int,int]),
    list.UniqueItems([int,1]),
    list.UniqueItems([int,string]),
    list.UniqueItems([{x:int},{x:int}]),
    list.UniqueItems([[1],[1.0]]),
    list.UniqueItems([{a:1,b:2},{b:2,a:1}]),
    list.UniqueItems([0.0,-0]),
    list.UniqueItems([1|2, 1|2]),
    list.UniqueItems([>1, >2]),
]
"#,
    );
    let result = run_rscue(dir.path(), &["export", "predicates.cue"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
        serde_json::json!({"v":[false,true,true,false,false,false,false,false,true]})
    );
}

#[test]
fn contains_checks_private_fields_and_skips_nonmatching_symbolic_elements() {
    let dir = FixtureDir::new("contains-symbolic");
    dir.write(
        "data.cue",
        r#"import "list"
values: [
    list.Contains([int, 1], 1),
    list.Contains([int], 1),
    list.Contains([[int]], [int]),
    list.Contains([[int]], [1]),
    list.Contains([{x:int}], {x:int}),
    list.Contains([{x:1}], {x:int}),
    list.Contains([{x:1}], {x:1, _b:2}),
    list.Contains([{x:1}], {x:1, #B:2}),
    list.Contains([{x:1, _b:2}], {x:1, _b:2}),
    list.Contains([{x:1, #B:2}], {x:1, #B:3}),
    list.Contains([{x!:1}], {x:1}),
    list.Contains([{x:1, y?:2}], {x:1}),
]
a: [{x:1,#B:2}] & list.Contains({x:1,#B:2})
b: [{x:1,_b:2}] & list.Contains({x:1,_b:2})
"#,
    );
    let result = run_rscue(dir.path(), &["export", "data.cue"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let value = serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap();
    assert_eq!(
        value["values"],
        serde_json::json!([
            true, false, true, false, true, false, false, false, true, false, false, true
        ])
    );
    dir.write(
        "invalid.cue",
        r#"import "list"
a: [{x:1,#B:2}] & list.Contains({x:1,#B:3})
b: [{x:1,_b:2}] & list.Contains({x:1,_b:3})
"#,
    );
    let result = run_rscue(dir.path(), &["vet", "-c=false", "invalid.cue"]);
    assert!(!result.status.success());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("list.Contains({x:1,#B:3})"), "{stderr}");
    assert!(stderr.contains("list.Contains({x:1,_b:3})"), "{stderr}");
}

#[test]
fn contains_retains_incomplete_scalar_arguments_for_concrete_validation() {
    let dir = FixtureDir::new("contains-incomplete");
    dir.write(
        "args.cue",
        r#"import "list"
a: [1] & list.Contains(int)
b: list.Contains([1], 1|2)
c: list.Contains([1], 1|2.0|true)
d: list.Contains([1], int)
"#,
    );
    let schema = run_rscue(dir.path(), &["vet", "-c=false", "args.cue"]);
    assert!(
        schema.status.success(),
        "{}",
        String::from_utf8_lossy(&schema.stderr)
    );
    let concrete = run_rscue(dir.path(), &["vet", "-c", "args.cue"]);
    assert!(!concrete.status.success());
    let stderr = String::from_utf8(concrete.stderr).unwrap();
    for message in [
        "does not satisfy list.Contains(int)): non-concrete argument 1",
        "unresolved disjunction 1 | 2 (type int)",
        "unresolved disjunction 1 | 2.0 | true (type (bool|number))",
        "error in call to list.Contains: non-concrete argument 1",
    ] {
        assert!(stderr.contains(message), "{stderr}");
    }
}

#[test]
fn list_elements_check_composite_validators_after_combining_their_inputs() {
    let dir = FixtureDir::new("list-validators");
    let rule = r#"matchN(1, [{kind?: "ip"}, {kind?: "dns"}]) & {kind?: string}"#;
    let valid = r#"[{kind: "ip"}, {kind: "dns"}]"#;
    for src in [
        format!("x: [...({rule})] & {valid}"),
        format!("x: {valid} & [...({rule})]"),
        format!("x: [{rule}] & [{{kind: \"dns\"}}]"),
        format!("x: [{{kind: \"ip\"}}] & [{rule}]"),
    ] {
        dir.write("input.cue", &src);
        let out = run_rscue(dir.path(), &["export", "input.cue"]);
        assert!(out.status.success(), "{src}: {out:?}");
    }
    for src in [
        format!("x: {rule}"),
        format!("x: [{rule}]"),
        format!("x: [...({rule})] & [{{}}]"),
        format!(r#"x: [...({rule})] & [{{kind:"ip"}}, {{kind:"other"}}]"#),
    ] {
        dir.write("input.cue", &src);
        let out = run_rscue(dir.path(), &["export", "input.cue"]);
        assert!(!out.status.success(), "{src}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("matchN"),
            "{src}: {out:?}"
        );
    }
    dir.write("input.cue", &format!("#T: {{rows?: [...({rule})]}}"));
    for (row, ok) in [
        (r#"{"kind":"ip"}"#, true),
        (r#"{"kind":"other"}"#, false),
        ("{}", false),
    ] {
        dir.write("data.json", &format!(r#"{{"rows":[{row}]}}"#));
        let out = run_rscue(
            dir.path(),
            &["vet", "-c", "-d", "#T", "input.cue", "data.json"],
        );
        assert_eq!(out.status.success(), ok, "{row}: {out:?}");
    }
}

#[test]
fn list_validation_combines_named_and_conditional_rules_without_losing_closedness() {
    let dir = FixtureDir::new("list-conjunctions");
    dir.write(
        "schema.cue",
        r#"
        let One = matchN(1, [{kind?: "ip"}, {kind?: "dns"}])
        #T: [...(One & {kind?: string})]
        #Row: {rows?: [...({a?: int} & {b?: int})]}
    "#,
    );
    let export = |source: &str| {
        dir.write("input.cue", source);
        run_rscue(dir.path(), &["export", "schema.cue", "input.cue"])
    };
    let out = export(
        r#"
        x: #T & [{}, {}] & [{kind: "dns"}, {kind: "ip"}]
        y: [...(matchIf({kind?: "ip"}, {count?: 1}, {count?: 2}) &
                 {kind?: string, count: 2})] & [{kind: "dns"}]
        z: {rows: [{a: 1, b: 2}]} & #Row
    "#,
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"x":[{"kind":"dns"},{"kind":"ip"}],
            "y":[{"kind":"dns","count":2}],"z":{"rows":[{"a":1,"b":2}]}})
    );
    for bad in [
        r#"x: #T & [{}] & [{kind: "invalid"}]"#,
        r#"x: #Row & {rows: [{a: 1, b: 2, c: 3}]}"#,
        r#"x: [...(matchIf({kind?: "ip"}, {count?: 1}, {count?: 2}) & {kind?: string, count: 2})] & [{kind: "ip"}]"#,
    ] {
        assert!(!export(bad).status.success(), "{bad}");
    }
}
