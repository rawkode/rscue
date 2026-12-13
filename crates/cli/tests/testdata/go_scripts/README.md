# Upstream CLI scripts

The `.txtar` files in this directory are unchanged copies from
[Go CUE v0.18.0](https://github.com/cue-lang/cue/tree/81b90d2963ed1d60b99306e45507fe6d73f37bb5/cmd/cue/cmd/testdata/script).
Copyright The CUE Authors, Apache License 2.0.

[`go_scripts.rs`](../../go_scripts.rs) runs the selected scripts against
`rscue`. The suite covers module management, registry authentication, source
formatting and migration, definitions, data import, Go package and CRD conversion,
evaluation, validation, export, workflows and the language server.

```sh
cargo test --locked -p rscue-cli --test go_scripts
RSCUE_GO_BIN="$(command -v go)" cargo test --locked -p rscue-cli --test go_scripts -- --ignored go_source_with_toolchain
```

The first command uses the JSON examples embedded in the Go conversion
scripts. The second requires Go 1.27 or later and also regenerates the JSON,
checks package selection and exercises transitive imports using a local
module proxy. Workflows require POSIX tools. Registry scripts use local
servers, temporary Git repositories and isolated credentials.

Copy new scripts from the same revision. Keep upstream assertions intact and
extend the runner when a script uses a new directive. The command groups
must each select at least one script.
