# rscue

Evaluate [CUE](https://cuelang.org/), validate configuration and export data
from the command line or a Rust program. The evaluator, formatter, module
resolver and registry client run in Rust. They work without a Go CUE binary.

## Highlights

- **Validate data.** Use `matchN` and `matchIf` in schemas, validate JSONL records with one compiled schema and inspect errors at the original input locations.
- **Use shared modules.** Fetch a [Kubernetes schema from CUE Central](docs/modules.md#try-a-kubernetes-schema), use a private OCI registry or reuse a populated CUE cache offline.
- **Convert formats.** Work with JSON, JSONL, YAML, TOML, text and binary data. Generate CUE from JSON Schema, OpenAPI, Protobuf, Go declarations and [Kubernetes CRDs](docs/cli.md#generate-cue-from-kubernetes-crds).
- **Maintain a project.** Format files, print definitions, trim redundant fields, migrate modules and connect an editor to the language server.
- **Embed CUE.** Load a project from disk or a virtual filesystem and inspect evaluated values through borrowed Rust views.

## Installation

Install the latest published CLI from [crates.io](https://crates.io/crates/rscue-cli).

```bash
cargo install rscue-cli --locked
```

For the features described here, build this checkout with Rust `1.100+`.

```bash
git clone https://github.com/rawkode/rscue.git
cd rscue
cargo build --release --locked -p rscue-cli
# Binary is at target/release/rscue
```

## CLI Quick Start

For an example you can run in an empty directory, follow the
[CLI guide](docs/cli.md). In an existing project, try the following commands.

```bash
# Export a CUE package as JSON (defaults to `.`)
rscue export .

# Export a specific path as YAML, or extract a single expression
rscue export --out yaml ./services/api
rscue eval -e env.production ./projects/web

# Inject @tag(...) values at evaluation time
rscue export -t env=production -t region=eu-west .

# Validate a CUE package or check JSON/YAML data against a CUE schema
rscue vet .
rscue vet schema.cue data.json
rscue vet -d '#Config' schema.cue config.yaml

# Print version information
rscue version
```

### Commands

| Task | Commands |
| --- | --- |
| Inspect values or definitions | `rscue eval`, `rscue def` |
| Produce concrete output or validate data | `rscue export`, `rscue vet` |
| Format, simplify or migrate a package | `rscue fmt`, `rscue trim`, `rscue fix` |
| Generate CUE from existing data or code | `rscue import`, `rscue get go`, [`rscue get crd`](docs/cli.md#generate-cue-from-kubernetes-crds) |
| Manage modules, registries and credentials | [`rscue mod`, `rscue login`](docs/modules.md) |
| Run a trusted workflow | [`rscue cmd`](docs/cli.md#run-a-workflow) |
| Start an editor server | [`rscue lsp`](docs/cli.md#connect-an-editor) |
| Identify the build and language version | `rscue version` |

Use `-e` to select an expression, `-d` to select a schema for input data,
`-t` to inject tags and `-C` to change the working directory. `export` defaults
to JSON. Select a different format with `--out`. Run `rscue <command> --help`
for options supported by that command.

**Only run `rscue cmd` on trusted projects.** Workflow tasks can execute
programs, read and write files and make network requests.

## Library Usage (Rust)

Add `rscue-evaluator` and `rscue-export` to your `Cargo.toml`, then evaluate CUE sources or directories in-process.

```rust
use rscue_evaluator::{CueEvaluator, EvalOptions};
use rscue_export::export_json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let evaluator = CueEvaluator::new();
    let output = evaluator.eval_source(
        r#"
        app: "api"
        port: *8080 | int
        url: "https://example.com:\(port)"
        "#,
        &EvalOptions::default(),
    )?;

    let json = export_json(&output.value)?;
    println!("{json}");
    Ok(())
}
```

Use `evaluator.eval_dir(work_dir, &["."], &EvalOptions::default())` to load full `cue.mod` modules and ancestor-inherited packages from disk.

### Validating batches

For independent JSONL records, use `rscue vet -d '#Row' schema.cue data.jsonl`.
The CLI compiles the schema once and validates each document on a shared worker
with a fresh evaluation graph. It keeps sources needed for diagnostics. A schema
that refers to fields supplied only by the input can require compilation together
with each record. YAML inputs are still parsed one file at a time.

Rust callers can use `CueEvaluator::compile_schema` with one loaded package root,
its source map and the filesystem used by the loader. Set `EvalOptions::expression`
to select a definition. Check loader and schema diagnostics before starting a
batch. Use `CompiledSchema::with_session` once around the input loop and call
`session.validate(&document, span)` for each concrete materialized value.
Results own their frozen data and can outlive the session.
[The integration tests](crates/cli/tests/session.rs) show the complete setup.

`has_errors()` checks hard errors in all roots and nested non-optional fields.
Incomplete values need a separate concreteness check. Use `struct_field_ref` to
borrow field metadata when traversing evaluated values.

## Performance

CLI wall-clock medians (`rscue export` vs Go `cue export --out json` `v0.18.0` on Linux `x86_64`, measured on commit `2b96988` with mimalloc, wildcard build/dependency pruning, parallel `./...` loading/evaluation with shared dependency pre-evaluation, `Arc`-shared HIR, lazy stdlib, and unification/export-freeze optimizations):

| Benchmark | `rscue` | Go `cue` | Speedup |
| --- | ---: | ---: | --- |
| `rawkode-academy` root (`.:cuenv`) | **15.72 ms** | 34.72 ms | **2.2x faster** |
| `rawkode-academy` website | **18.88 ms** | 100.64 ms | **5.3x faster** |
| `rawkode-academy` courses | **19.93 ms** | 81.81 ms | **4.1x faster** |
| `rawkode-academy` tartan | **16.67 ms** | 99.27 ms | **6.0x faster** |
| `rawkode-academy` `./projects/rawkode.academy/...` | **84.95 ms** | 4,650.89 ms | **54.8x faster** |
| `cuenv` schema | **9.60 ms** | 33.37 ms | **3.5x faster** |
| `cuenv` `examples/ci-aws-secrets` | **9.18 ms** | 25.51 ms | **2.8x faster** |
| Deep union chain (`#4512`, depth 30) | **9.80 ms** | 401.63 ms | **41.0x faster** |
| Inline union chain (`#4540`, depth 100) | **7.58 ms** | >1,500 ms (timeout) | **>197x faster** |

To compare two Linux release builds, run the following commands. Both scripts
report median elapsed time and peak RSS across five interleaved runs.

```bash
python3 scripts/bench_session.py /path/to/baseline target/release/rscue
python3 scripts/bench_vet.py /path/to/baseline target/release/rscue
```

## Compatibility & Status

The `0.18.x` series targets CUE `v0.18`. A Rust patch version identifies a
release of rscue. Run `rscue version` to see the specific CUE language target.
A module can set its own `language.version`. The CLI uses `v0.18.0` outside a
module, while library users can choose `EvalOptions::fallback_language_version`.

[Conformance results](AGENTS.md#4-recorded-differential--benchmark-baselines)
cover real projects, selected upstream CLI scripts and the CUE evaluation
corpus. The comparisons check exit status and structured data. Formatting,
diagnostic wording and some recursive schemas can still differ from Go CUE.
The [CLI guide](docs/cli.md) explains limitations of Go package discovery,
workflow execution and editor diagnostics. See the
[release notes](docs/release-0.18.1.md) for changes to public Rust types.

## Crates

| Crate | Description |
| --- | --- |
| [`rscue-cli`](crates/cli) | Command-line tools, schema imports, workflows and language server |
| [`rscue-evaluator`](crates/evaluator) | Demand-driven CUE lattice evaluator, unification, closedness, cycles, and comprehensions |
| [`rscue-parser`](crates/parser) | UTF-8 lexer, arena AST, CUE parser and formatter |
| [`rscue-hir`](crates/hir) | Scope resolution and HIR lowering |
| [`rscue-loader`](crates/loader) | `cue.mod` discovery, package loading, build tags, and OCI registry client |
| [`rscue-stdlib`](crates/stdlib) | Universe builtins, standard library packages and tool schemas |
| [`rscue-export`](crates/export) | JSON, YAML, CUE, TOML, text, binary and OpenAPI output |
| [`rscue-core`](crates/core) | Core traits, arenas, interning, diagnostics, arbitrary-precision numbers, and VFS |

## Contributing

See [AGENTS.md](AGENTS.md) for workspace architecture, trait conventions, conformance suites, benchmark harnesses, and release/crates.io publishing workflows.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT), at your option.
