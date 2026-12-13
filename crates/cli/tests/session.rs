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

#[test]
fn schema_sessions_isolate_documents_and_keep_frozen_results_alive() {
    use rscue_core::{InMemorySourceMap, Span, VecDiagnosticSink};
    use rscue_loader::{CuePackageLoader, LoadOptions, PackageLoader};
    use rscue_stdlib::json_fmt::unmarshal_json;

    let fs = MemoryFileSystem::new().with_file(
        "/proj/schema.cue",
        "package demo\n#Row: {name: string, values: [...int], ...}\n",
    );
    let mut map = InMemorySourceMap::new();
    let mut loader = CuePackageLoader::with_offline_fs(&fs);
    let loaded = loader
        .load_args(
            Path::new("/proj"),
            &["."],
            &LoadOptions::default(),
            &mut map,
            &mut VecDiagnosticSink::new(),
        )
        .unwrap();
    let schema = CueEvaluator::new()
        .compile_schema(
            &loaded,
            &mut map,
            &fs,
            &EvalOptions::default().with_expr("#Row"),
        )
        .unwrap();
    assert!(schema.diagnostics().is_empty());
    for _ in 0..2 {
        let first = schema
            .with_session(|session| {
                let first = session.validate(
                    &unmarshal_json(br#"{"name":"alpha","values":[1,2],"extra":{"nested":1}}"#)
                        .unwrap(),
                    Span::dummy(),
                );
                assert!(!first.has_errors());
                let invalid = session.validate(
                    &unmarshal_json(br#"{"name":7,"values":[]}"#).unwrap(),
                    Span::dummy(),
                );
                assert!(invalid.has_errors());
                let last = session.validate(
                    &unmarshal_json(br#"{"name":"beta","values":[3]}"#).unwrap(),
                    Span::dummy(),
                );
                assert!(!last.has_errors());
                assert_eq!(last.lookup_field("name").unwrap().as_str(), Some("beta"));
                assert!(last.lookup_field("extra").is_none());
                first
            })
            .unwrap();
        assert_eq!(first.lookup_field("name").unwrap().as_str(), Some("alpha"));
        assert_eq!(first.lookup_field("values").unwrap().list_len(), 2);
        assert!(matches!(
            first.struct_field_ref(0),
            Some((std::borrow::Cow::Borrowed(_), _))
        ));
    }
}

#[test]
fn selectors_do_not_shadow_user_fields() {
    let out = CueEvaluator::new()
        .eval_source(
            "_rscue_eval_expr_0: 42\nx: 7\n",
            &EvalOptions::default().with_expr("x + _rscue_eval_expr_0"),
        )
        .unwrap();
    assert_eq!(out.value.as_int().unwrap().to_string(), "49");
}

#[test]
fn field_presence_switches_replace_previous_constraints() {
    use rscue_core::{FieldInfo, FieldPresence};
    let field = FieldInfo::regular("x")
        .with_presence(FieldPresence::Optional)
        .with_presence(FieldPresence::Required);
    assert_eq!(field.presence(), FieldPresence::Required);
    assert!(field.is_required && !field.is_optional);
    let field = field.with_presence(FieldPresence::Regular);
    assert!(!field.is_required && !field.is_optional);
}

#[test]
fn standalone_sessions_can_opt_into_working_module_resolution() {
    let fs = MemoryFileSystem::new()
        .with_file(
            "/work/legacy/cue.mod/module.cue",
            "module: \"example.org/legacy@v0\"\nlanguage: version: \"v0.16.0\"\n",
        )
        .with_file("/work/legacy/main.cue", "package legacy\nlist: [1\n2\n]\n")
        .with_file(
            "/work/source.cue",
            "@extern(embed)\nvalue: string @embed(file=\"value.txt\")\n",
        )
        .with_file("/work/value.txt", "local data");
    let evaluator = CueEvaluator::new();
    let evaluate = |name: &str, options: &EvalOptions| {
        evaluator
            .eval_files_fs(&fs, Path::new("/work"), &[Path::new(name)], options)
            .unwrap()
    };

    let mut options = EvalOptions::default();
    let old = evaluate("legacy/main.cue", &options);
    assert!(
        old.diagnostics
            .iter()
            .any(|d| d.message.contains("before newline in list literal"))
    );
    let embedded = evaluate("source.cue", &options);
    assert_eq!(
        embedded.value.lookup_field("value").unwrap().as_str(),
        Some("local data")
    );

    options.load_options.use_working_module = true;
    options.fallback_language_version = Some("v0.17.0".into());
    let current = evaluate("legacy/main.cue", &options);
    assert!(!current.has_errors(), "{:?}", current.diagnostics);
    assert_eq!(current.value.lookup_field("list").unwrap().list_len(), 2);
    let standalone = evaluate("source.cue", &options);
    assert!(standalone.diagnostics.iter().any(|d| {
        d.message
            .contains("cannot embed files when not in a module")
    }));
}

#[test]
fn schema_top_probe_retains_definitions_on_embedded_scalars() {
    use rscue_core::{InMemorySourceMap, MaterializedValue, Span, VecDiagnosticSink};
    use rscue_loader::{CuePackageLoader, LoadOptions, PackageLoader};
    let fs = MemoryFileSystem::new().with_file(
        "/proj/schema.cue",
        r#"package demo
color: {"RED", #enumValue: 1} | {"BLUE", #enumValue: 2}
#red: 1
#blue: 2
#wrong: 2
#Color: #red | #blue
code: #Color
"#,
    );
    let mut map = InMemorySourceMap::new();
    let loaded = CuePackageLoader::with_offline_fs(&fs)
        .load_args(
            Path::new("/proj"),
            &["."],
            &LoadOptions::default(),
            &mut map,
            &mut VecDiagnosticSink::new(),
        )
        .unwrap();
    let schema = CueEvaluator::new()
        .compile_schema(&loaded, &mut map, &fs, &EvalOptions::default())
        .unwrap();
    let result = schema
        .with_session(|s| s.inspect(&MaterializedValue::Top, Span::dummy()))
        .unwrap();
    let mut local = schema.session();
    let plain = local.inspect(&MaterializedValue::Top, Span::dummy());
    for doc in [&result, &plain] {
        let code = doc.root().lookup_field("code").unwrap();
        assert!(!doc.is_direct_disjunction(code));
        assert_eq!(doc.integer_symbol(code, "blue").unwrap().to_i64(), Some(2));
        assert!(doc.integer_symbol(code, "wrong").is_none());
    }
    let valid = rscue_stdlib::json_fmt::unmarshal_json(br#"{"color":"RED","code":2}"#).unwrap();
    let merged = local.validate(&valid, Span::dummy());
    assert!(!merged.has_errors());
    assert_eq!(merged.lookup_field("color").unwrap().as_str(), Some("RED"));
    let color = result.root().lookup_field("color").unwrap();
    assert!(result.is_direct_disjunction(color));
    assert_eq!(color.disjunction_len(), 2, "{result:#?}");
    for (index, name) in ["RED", "BLUE"].into_iter().enumerate() {
        let (_, branch) = color.disjunction_variant(index).unwrap();
        assert_eq!(branch.as_str(), Some(name));
        let id = branch
            .lookup_field("#enumValue")
            .and_then(ValueView::as_int);
        assert_eq!(
            id.map(ToString::to_string),
            Some((index + 1).to_string()),
            "{result:#?}"
        );
    }
}
