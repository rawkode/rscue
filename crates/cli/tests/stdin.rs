use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn dash_input_handles_cue_imports_data_and_streamed_validation() {
    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rscue"))
            .current_dir(root.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let cue = run(
        &["export", "-", "-e", "answer"],
        "import \"strings\"\nanswer: strings.ToUpper(\"ok\")\n",
    );
    assert!(cue.status.success(), "{cue:?}");
    assert_eq!(cue.stdout, b"\"OK\"\n");
    for (args, text) in [
        (vec!["eval", "cue:", "-"], "n: 1+2"),
        (vec!["eval", "yaml:-"], "n: 3"),
        (vec!["eval", "json:", "-"], "{\"n\":3}"),
    ] {
        let out = run(&args, text);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"n: 3\n");
    }
    let invalid = run(&["eval", "data:", "-"], "n: 3\nm: n\n");
    assert!(!invalid.status.success(), "{invalid:?}");
    assert_eq!(
        invalid.stderr,
        b"references not allowed in data mode:\n    -:2:4\n"
    );
    let valid = run(&["eval", "graph:", "-"], "n: 3\nm: n\n");
    assert!(valid.status.success(), "{valid:?}");
    assert_eq!(valid.stdout, b"n: 3\nm: 3\n");
    std::fs::write(root.path().join("schema.cue"), "n: int & >0\n").unwrap();
    let args = ["vet", "schema.cue", "jsonl:", "-"];
    let valid = run(&args, "{\"n\":1}\n{\"n\":2}\n");
    assert!(valid.status.success(), "{valid:?}");
    let invalid = run(&args, "{\"n\":1}\n{\"n\":-1}\n");
    assert!(!invalid.status.success(), "{invalid:?}");
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("out of bound"),
        "{invalid:?}"
    );
    assert_eq!(root.path().read_dir().unwrap().count(), 1);
}
