//! Workflow imports describe ordinary data. Import and evaluation must never
//! run processes, even when all of the task inputs are known.
use rscue_core::ValueView;
use rscue_evaluator::{CueEvaluator, EvalOptions};

#[test]
fn evaluates_task_schemas_as_data() {
    let result = CueEvaluator::new()
        .eval_source(
            r#"package sample
import (
    "tool/cli"
    "tool/exec"
    "tool/file"
    "tool/http"
    "tool/os"
)
a: exec.Run & {cmd: "does-not-exist", stdout: string}
b: cli.Print & {text: a.stdout}
c: file.Read & {filename: "does-not-exist"}
d: http.Get & {url: "invalid"}
e: os.Getenv & {TEST: string}
"#,
            &EvalOptions::default(),
        )
        .unwrap();
    for (name, id) in [
        ("a", "tool/exec.Run"),
        ("b", "tool/cli.Print"),
        ("c", "tool/file.Read"),
        ("d", "tool/http.Do"),
        ("e", "tool/os.Getenv"),
    ] {
        assert_eq!(
            result
                .value
                .lookup_field(name)
                .unwrap()
                .lookup_field("$id")
                .unwrap()
                .as_str(),
            Some(id)
        );
    }
    let a = result.value.lookup_field("a").unwrap();
    assert!(!a.lookup_field("success").unwrap().is_concrete());
    assert!(
        !result
            .value
            .lookup_field("b")
            .unwrap()
            .lookup_field("text")
            .unwrap()
            .is_concrete()
    );
}
