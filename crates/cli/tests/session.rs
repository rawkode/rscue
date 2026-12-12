use rscue_cli::{
    diag::RichDiagnosticRenderer,
    output::BufferSink,
    target::{EvalRequest, execute_eval_request_with_fs},
    traits::CliContext,
};
use rscue_core::{MemoryFileSystem, ValueView};
use rscue_evaluator::{CueEvaluator, EvalOptions};
use std::path::Path;

#[test]
fn errors_include_nested_and_secondary_roots_but_not_incompleteness() {
    let evaluator = CueEvaluator::new();
    let opts = EvalOptions::default();
    for source in ["x: [1 & 2]", "1 & 2"] {
        let fs = MemoryFileSystem::new()
            .with_file("/ws/a/a.cue", "package a\nx: int\n")
            .with_file("/ws/b/b.cue", format!("package b\n{source}\n"));
        let output = evaluator
            .eval_fs(fs, Path::new("/ws"), &["./..."], &opts)
            .unwrap();
        assert!(!output.value.has_errors());
        assert!(output.roots[1].1.has_errors());
        assert!(output.has_errors());
    }
    assert!(
        !evaluator
            .eval_source("x?: 1 & 2\ny: string", &opts)
            .unwrap()
            .has_errors()
    );
}

#[test]
fn embedded_files_use_the_supplied_file_system() {
    let fs = MemoryFileSystem::new()
        .with_file(
            "/proj/cue.mod/module.cue",
            "module: \"example.com/proj\"\nlanguage: version: \"v0.18.0\"\n",
        )
        .with_file(
            "/proj/main.cue",
            "@extern(embed)\npackage proj\nt: string @embed(file=\"notes.txt\")\n",
        )
        .with_file("/proj/notes.txt", "hello embed");
    let mut stdout = BufferSink::new();
    let mut stderr = BufferSink::new();
    let renderer = RichDiagnosticRenderer::new();
    let mut ctx = CliContext::new("/proj".into(), &mut stdout, &mut stderr, &renderer);
    let batch = execute_eval_request_with_fs(
        &mut ctx,
        &fs,
        &CueEvaluator::new(),
        &EvalRequest {
            inputs: &[],
            eval_options: &EvalOptions::default(),
            expressions: &[],
            schemas: &[],
            independent_data_docs: false,
            require_schema_for_data: false,
        },
    )
    .unwrap();
    assert_eq!(
        batch.items[0].1.lookup_field("t").unwrap().as_str(),
        Some("hello embed")
    );
}
