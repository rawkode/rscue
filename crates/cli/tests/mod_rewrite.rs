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

#[test]
fn upgrading_nested_aliases_retains_their_lexical_self_binding() {
    let dir = module();
    let root = dir.path();
    let path = root.join("app.cue");
    fs::write(
        &path,
        r#"package app
outer: {
    self: "shadow"
    job: X={count: 2, next: X.count + 1}
}
t: {
    self=bar: {count: 1}
    job: Y={count: 3, next: Y.count + self.count}
}
"#,
    )
    .unwrap();
    let before = run(root, &["export", "."]);
    assert!(before.status.success(), "{before:?}");
    let upgrade = run(root, &["mod", "upgrade", "v0.18.0"]);
    assert!(upgrade.status.success(), "{upgrade:?}");
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches(" = __self").count(), 2, "{text}");
    let after = run(root, &["export", "."]);
    assert!(after.status.success(), "{after:?}");
    assert_eq!(before.stdout, after.stdout);
}

#[test]
fn a_failed_stage_never_advances_the_version_or_writes_other_sources() {
    let dir = module();
    let root = dir.path();
    let module = root.join("cue.mod/module.cue");
    let original = fs::read(&module).unwrap();
    let source = "package app\nX=a: {b: X.c,c:1}\n";
    let a = root.join("a.cue");
    let z = root.join("z.cue");
    for path in [&a, &z] {
        fs::write(path, source).unwrap();
    }
    let writable = fs::metadata(&z).unwrap().permissions();
    let mut locked = writable.clone();
    locked.set_readonly(true);
    fs::set_permissions(&z, locked).unwrap();
    let result = run(root, &["mod", "upgrade", "--force", "v0.18.0"]);
    fs::set_permissions(&z, writable).unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert_eq!(fs::read(&module).unwrap(), original);
    assert_eq!(fs::read_to_string(&a).unwrap(), source);
    assert_eq!(fs::read_to_string(&z).unwrap(), source);
}

#[test]
fn trim_checks_every_root_and_keeps_explicit_overrides() {
    let dir = module();
    let root = dir.path();
    fs::create_dir(root.join("sub")).unwrap();
    let file = root.join("main.cue");
    let original = r#"package app
#Server: {port: *8080 | int, name: string}
a: #Server & {port: 8080, name: "a"}
b: #Server & {port: 443, name: "b"}
copy: b.port
"#;
    fs::write(&file, original).unwrap();
    fs::write(root.join("sub/sub.cue"), "package app\ncheck: a.name\n").unwrap();
    let before = run(root, &["export", "./..."]);
    assert!(before.status.success(), "{before:?}");
    let dry = run(root, &["trim", "-n", "./..."]);
    assert!(dry.status.success(), "{dry:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    let trimmed = run(root, &["trim", "./..."]);
    assert!(trimmed.status.success(), "{trimmed:?}");
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(text.matches("8080").count(), 1, "{text}");
    assert!(text.contains("443") && text.contains("b.port"));
    let after = run(root, &["export", "./..."]);
    assert_eq!(after.stdout, before.stdout);
    assert!(run(root, &["trim", "./..."]).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
}

#[test]
fn simplify_does_not_capture_references_or_hide_fields_in_comments() {
    let dir = module();
    let root = dir.path();
    let file = root.join("main.cue");
    fs::write(
        &file,
        r#"package example

x: 1
child: {
    "x": 2
    read: x
}
items: {
    a: 1 // keep
    [_]: _, t: 5
}
"#,
    )
    .unwrap();
    let before = run(root, &["export", "."]);
    assert!(before.status.success(), "{before:?}");
    let data: serde_json::Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(data["child"]["read"], 1);
    assert_eq!(data["items"]["t"], 5);
    let result = run(root, &["fmt", "-s", "."]);
    assert!(result.status.success(), "{result:?}");
    let after = run(root, &["export", "."]);
    assert!(after.status.success(), "{after:?}");
    assert_eq!(before.stdout, after.stdout);
    let once = fs::read_to_string(&file).unwrap();
    assert!(once.contains("// keep\n"), "{once}");
    assert!(run(root, &["fmt", "-s", "."]).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), once);
}
