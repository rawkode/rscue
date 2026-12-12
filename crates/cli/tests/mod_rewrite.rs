use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn module() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("cue.mod")).unwrap();
    fs::write(
        root.path().join("cue.mod/module.cue"),
        "module: \"example.org/old@v1\"\nlanguage: version: \"v0.17.0\"\n",
    )
    .unwrap();
    root
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rscue"))
        .current_dir(dir)
        .args(args)
        .env("CUE_REGISTRY", "none")
        .output()
        .unwrap()
}

#[test]
fn rename_updates_only_matching_imports_and_retains_package_qualifiers() {
    let dir = module();
    let root = dir.path();
    for sub in ["child", "nested/cue.mod", ".git"] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    let source = r#"@if(dev)

package child

import (
    a "example.org/old@v1" // example.org/old
    "example.org/old/util"
    "example.org/old/sub:other"
    "example.org/old@v2"
    "example.org/oldish"
)

description: "example.org/old"
"#;
    for file in ["child/main_tool.cue", "nested/a.cue", ".git/b.cue"] {
        fs::write(root.join(file), source).unwrap();
    }
    let out = run(
        &root.join("child"),
        &["mod", "rename", "another.org/new@v3"],
    );
    assert!(out.status.success(), "{out:?}");
    let changed = fs::read_to_string(root.join("child/main_tool.cue")).unwrap();
    assert_eq!(
        changed,
        source
            .replace("example.org/old@v1", "another.org/new@v3:old")
            .replace("example.org/old/", "another.org/new/")
    );
    for file in ["nested/a.cue", ".git/b.cue"] {
        assert_eq!(fs::read_to_string(root.join(file)).unwrap(), source);
    }
    assert!(
        fs::read_to_string(root.join("cue.mod/module.cue"))
            .unwrap()
            .contains("another.org/new@v3")
    );
}

#[test]
fn failed_rename_leaves_source_and_module_untouched() {
    let dir = module();
    let root = dir.path();
    let module = root.join("cue.mod/module.cue");
    let before = fs::read(&module).unwrap();
    let file = root.join("a.cue");
    let source = "package a\nimport \"example.org/old\"\n";
    fs::write(&file, source).unwrap();
    fs::write(root.join("z.cue"), "package z\na: {\n").unwrap();
    for name in ["example.org/new@v1.2.3", "example.org/new"] {
        let out = run(root, &["mod", "rename", name]);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(fs::read(&module).unwrap(), before);
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
    }
}
