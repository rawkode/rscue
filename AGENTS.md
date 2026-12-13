# AGENTS.md — Engineering & Automation Guide

This document holds the architectural rules, trait map, conformance baselines, benchmark commands, and release mechanics for contributors and coding agents working on `rscue`. For user-facing installation, CLI usage, and overview, see [README.md](README.md).

## 1. Design & Coding Rules

1. **Always use traits at subsystem boundaries.**
   - Favor **static dispatch** (`<T: Trait>` / `impl Trait`) on hot paths (lexing, interning, arena access, numeric ops, scope resolution, HIR lowering, unification, evaluation, and streaming export) to avoid virtual-call overhead.
   - Use **object-safe `dyn Trait`** only at cold boundaries (CLI command dispatch, VFS, diagnostic sinks, stdlib plugin registry/validators, conformance runners).
2. **Performance-first data structures.**
   - Use `VecArena<I, T>` with `u32` typed `Idx` handles, `FxInterner` (`LabelId(u32)` encoding `LabelKind` + `PkgId` scope for package-private `_`/`_#` fields), `SmallVec` for conjuncts/disjuncts/small field lists, `FxHashMap`, `Arc` CoW sharing for structural DAG values, lazy topological export sorting, lazy `field_index` hash map allocation (linear scan for `<= 8` fields), and regex/closed-def/unification memo caches.
   - Preserve the release profile in `Cargo.toml` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`).
   - Keep the `32 MiB` scoped worker stack in `crates/evaluator/src/session.rs` and `16 MiB` Rayon stack in `crates/conformance/tests/` so deep acyclic evaluation chains never overflow default thread stacks.
3. **CI-safe tests.**
   - Differential/corpus tests referencing `/home/antigravity/fixtures/*` or `/go/bin/cue` **must** guard on directory/binary existence (`if !path.is_dir() { return; }` / `Path::new("/go/bin/cue").exists()`) so `cargo test --workspace` succeeds on clean GitHub Actions runners without local fixtures.
4. **Git workflow.**
   - Use Conventional Commits (`feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`) scoped to logical changes (`feat(evaluator): ...`, `test(conformance): ...`, `ci(publish): ...`).
   - Keep `Cargo.lock` synced whenever crate manifests or dependencies change (`--locked` must always pass).

## 2. Workspace Architecture & Trait Map

Nine crates under `crates/` (MSRV `1.100`, Rust `2024` edition):

| Crate | Directory | Role | Key Traits & Types |
| --- | --- | --- | --- |
| `rscue-core` | [`crates/core`](crates/core) | Arenas, interning, spans, diagnostics, arbitrary-precision numbers, VFS, `ValueView` | `Arena`, `SliceArena`, `Idx`, `Interner` (`FxInterner`, `LabelId`, `PkgId`), `Spanned`, `SourceFile`, `SourceMap` (`InMemorySourceMap`, `DynSourceMap`), `DiagnosticSink` (`VecDiagnosticSink`), `FileSystem` (`OsFileSystem`, `MemoryFileSystem`), `FileMetadata`, `NumericOps` (`CueNumericOps`, `CueInt`, `CueFloat`), `ValueView`, `ValidatorFn`, `ValidatorConstraint` |
| `rscue-parser` | [`crates/parser`](crates/parser) | Zero-copy UTF-8 lexer with auto-comma insertion, recursive-descent/Pratt parser, arena AST, source formatting | `Lexer` (`CueLexer`), `TokenStream` (`CueTokenStream`), `Parser` (`CueParser`), `AstArena`, `AstVisitor`, `format_source` |
| `rscue-loader` | [`crates/loader`](crates/loader) | Package discovery, ancestor inheritance, `@if(...)` tags, `modload` dependency tidying, `module` paths, `semver`, `cueversion`, module zip creation, Git-backed module publishing, module mirroring, `module.cue` fixing and editing, OCI registry push, fetch, cache, and auth (`logins.json`, Docker credentials) | `HeaderScanner` (`FastHeaderScanner`), `ModFileParser` (`CueModFileParser`: `parse_mod_file`, `parse_strict`, `parse_non_strict`, `parse_local`), `SourceKind`, `Registry` (`CacheRegistry`), `BuildFilter` (`DefaultBuildFilter`), `OciRegistryClient` (`UreqOciRegistryClient`, `OfflineRegistryClient`), `OciPushClient` (`UreqOciRegistryClient`), `OciMirrorSource` and `OciMirrorDestination` (`UreqOciRegistryClient`), `modzip::File`, `modzip::CheckedFiles`, `modzip::create` / `modzip::create_from_dir`, `Vcs` (`GitVcs`), `VcsStatus`, `publish::Metadata`, `PublishMode`, `PublishOutcome`, `PublishedModule`, `mirror::MirrorOptions`, `mirror::mirror_version`, `modedit::fix_legacy`, `modedit::ModuleEdit`, `modedit::edit_module_files` (`edit_module_file`, `edit_local_module_file`, `LocalChange`), `ModuleRegistry` (`CueModuleRegistry`), `PackageLoader` (`CuePackageLoader`, `DefaultCueLoader`), `CredentialHelper` (`ExecCredentialHelper`), `DockerConfig`, `CueLogins`, `RegistryOAuth`, `auth::Environment` |
| `rscue-stdlib` | [`crates/stdlib`](crates/stdlib) | Universe builtins (`and`, `or`, `div`, `mod`, `quo`, `rem`, `len`, `close`, `error`) plus `matchN`, `matchIf`, standard library packages and CUE tool schemas | `BuiltinFn`, `StdlibPackage`, `StdlibRegistry` (`DefaultStdlibRegistry`) |
| `rscue-export` | [`crates/export`](crates/export) | JSON, YAML 1.2, CUE, TOML, text, binary and OpenAPI encoders | `Exporter`, `DynExporter`, `AnyExporter`, `FormatWriter` (`IoFormatWriter`, `FmtFormatWriter`), `ExportOptions`, `JsonExporter`, `YamlExporter`, `CueExporter`, `TextExporter`, `BinaryExporter`, `TomlExporter` |
| `rscue-hir` | [`crates/hir`](crates/hir) | Lexical/package/universe scope resolution and arena HIR lowering | `ScopeResolver` (`CueScopeResolver`), `Compiler` (`CueCompiler`), `HirArena`, `HirVisitor` |
| `rscue-evaluator` | [`crates/evaluator`](crates/evaluator) | Demand-driven lattice unification, closedness, cycles, bounds, defaults, comprehensions | `EvalContext`, `Evaluator`, `Unifier` (`CueUnifier`), `Subsumer` (`CueSubsumer`), `BoundChecker` (`CueBoundChecker`), `ClosednessPolicy` (`CueClosednessPolicy`), `CycleDetector` (`CueCycleDetector`), `DefaultResolver` (`CueDefaultResolver`), `ComprehensionEngine`, `CueEvalEngine`, `CueEvaluator`, `CompiledSchema`, `SchemaSession`, `EvaluatedValue`, `ArenaView` |
| `rscue-cli` | [`crates/cli`](crates/cli) | Evaluation, validation, data and schema conversion, rewriting, module management, trusted workflows and LSP | `CliCommand` (`EvalCommand`, `ExportCommand`, `VetCommand`, `VersionCommand`, `LoginCommand`, `ModInitCommand`, `ModResolveCommand`, `ModTidyCommand`, `ModGetCommand`, `ModMirrorCommand`, `ModPublishCommand`, `ModFixCommand`, `ModEditCommand`, `ModRegistryCommand`, `ModRenameCommand`, `ModUpgradeCommand`), `OutputSink` (`StdoutSink`, `StderrSink`, `FileSink`, `BufferSink`, `SinkFormatWriter`), `DiagnosticRenderer` (`RichDiagnosticRenderer`, `CommandRenderer`) |
| `rscue-conformance` | [`crates/conformance`](crates/conformance) | Internal conformance suite (`publish = false`): Go `cue` oracle, `txtar` runner, scaling harness, Criterion benches | `TestCaseRunner` (`RscueEvalRunner`, `RscueBinaryRunner`, `RscueStubRunner`), `DiffOracle` (`GoCueOracle`), `PerfScenario`, `ScalingRunner`, `TxtarArchive`, `BaselineReport`, `cue_baseline`, `cue_issues_perf` |

### Crate Dependency DAG

Each row lists the direct internal runtime dependencies. Names omit the
`rscue-` prefix. Cargo builds each dependency before its consumer.

| Crate | Dependencies |
| --- | --- |
| core | None |
| parser | core |
| hir | core, parser |
| loader | core, parser |
| export | core, parser with the `schema` feature |
| stdlib | core, export with `schema` |
| evaluator | core, hir, loader, parser, stdlib |
| cli | core, evaluator, export with `schema`, loader with `memory-registry`, parser, stdlib |
| conformance | core, evaluator, export, loader |

Keep task execution in the CLI. The standard library provides CUE task
schemas. Importing a schema during evaluation must not start a process.

## 3. Verification, Conformance, & Benchmarking Commands

Use `-j 1` on small runners to bound memory during release builds and tests.

```bash
cargo clippy --locked --workspace --all-targets -j 1 -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps -j 1
cargo test --locked --workspace -j 1
cargo build --locked --release -p rscue-cli -j 1
```

Set `GO_CUE_BIN` to the absolute path of Go CUE v0.18.0. If `CUE_BIN` is
set it takes precedence in the conformance oracle. Use `RSCUE_BIN` for the
Rust CLI. The ordinary suite uses local test registries and skips external
prerequisites. Run the following explicitly when the tools are available.

```bash
export RSCUE_BIN="$PWD/target/release/rscue"
cargo test --locked -p rscue-cli --test go_cue_smoke --test mod_registry -- --ignored
RSCUE_GO_BIN="$(command -v go)" cargo test --locked -p rscue-cli --test go_scripts -- --ignored go_source_with_toolchain
# Requires access to CUE Central
cargo test --locked -p rscue-cli --test central_registry -- --ignored
```

Set `CUE_FIXTURES_DIR` to the parent of the checkouts listed below. For
Milestone A, populate the CUE module cache before generating the inventory.
The inventory contains local paths. Regenerate it with `--force` after moving
a checkout. Milestone B only needs the upstream CUE checkout and the oracle.

```bash
CUE_REGISTRY=none python3 scripts/conformance_baseline.py
CUE_REGISTRY=none cargo test --locked -p rscue-conformance --release -j 1 -- --nocapture --test-threads=1
cargo bench --locked -p rscue-conformance --bench cue_baseline -j 1 -- --test
cargo bench --locked -p rscue-conformance --bench cue_issues_perf -j 1 -- --test
```

## 4. Recorded Differential & Benchmark Baselines

### Milestone A

The following checkouts were tested against Go CUE v0.18.0 with a warm
cache and `CUE_REGISTRY=none`. A matching rejected export counts toward
status parity. JSON comparison covers the successful exports.

| Directory | Revision | Export matches | Successful | Rejected |
| --- | --- | ---: | ---: | ---: |
| [rawkode-academy](https://github.com/rawkode-academy/rawkode-academy) | `e30d4747` | 87/87 | 76 | 11 |
| [cuenv](https://github.com/cuenv/cuenv) | `e0073321` | 64/64 | 58 | 6 |
| [intar-dev](https://github.com/intar-dev/intar-dev) | `d2dd9bdc` | 4/4 | 4 | 0 |

Both `eval` and `vet` matched the recorded statuses on 155/155 targets.
In the separate validation suites, Tartan accepted all 13 valid cases
and rejected all 52 invalid cases. The cuenv schema suite accepted 14/14
and rejected 39/39.

### Milestone B

Use [cue-lang/cue](https://github.com/cue-lang/cue) at
`81b90d2963ed1d60b99306e45507fe6d73f37bb5` in the `cue` directory.
[CI](.github/workflows/ci.yml) checks the upstream `cue/testdata` and
`cue/format/testdata` archives.
The runner passes standalone anonymous files explicitly, including archives
with more than one source.

| Comparison | Matches |
| --- | ---: |
| `eval` exit status | 492/492 |
| `export` exit status and JSON | 490/492 |
| `export --go-cue-0-18-compat` exit status and JSON | 492/492 |
| Compile-only status versus Go `eval` on the compile subset | 10/13 |

Two upstream cases marked `@test(eq:todo)` have separate regression tests.
`definitions/dynamic` keeps `chained.foo`. `cycle/issue2627` completes the
JSON value after resolving the cycle. The compile-only comparison is
informational because a range error, closedness and a structural cycle are
reported at evaluation time.

The formatter test reads 876 source files from both directories. Go CUE
v0.18.0 accepts 777 with `--language-version=v0.17.0`. For those files CI
requires byte-for-byte equality and a stable second pass, both with and
without `--simplify`. The remaining 99 include intentionally invalid input.
Run `cargo test --locked -p rscue-conformance --lib upstream_formatter -- --nocapture`
with the fixture and binary settings from section 3.

The [CLI test scripts](crates/cli/tests/testdata/go_scripts/README.md)
are separate from the archive counts.

### Historical Benchmark Reference

The following earlier measurements predate the current corpus and release
candidate. See [README.md](README.md#performance) for current comparisons.

**CLI 5-run median (`target/release/rscue export` vs `/go/bin/cue export --out json`):**

| Target | Pre-Opt `rscue` | Optimized `rscue` | Go `cue v0.18.0` | Speedup vs Go |
| --- | ---: | ---: | ---: | --- |
| `intar-dev .` | 560.31 ms | **166.68 ms** | 422.80 ms | **2.54x** |
| `rawkode-academy .` | 24.33 ms | **19.43 ms** | 56.95 ms | **2.93x** |
| `rawkode-academy ./projects/rawkode.academy/` | 27.98 ms | **20.07 ms** | 63.18 ms | **3.15x** |
| `rawkode-academy ./projects/rawkode.academy/website` | 124.93 ms | **46.92 ms** | 142.52 ms | **3.04x** |
| `rawkode-academy ./projects/rawkode.academy/platform/courses/` | 88.72 ms | **40.95 ms** | 122.87 ms | **3.00x** |
| `rawkode-academy ./projects/tartan` | 74.24 ms | **34.33 ms** | 165.30 ms | **4.81x** |
| `cuenv ./examples/ci-aws-secrets/` | 24.21 ms | **16.45 ms** | 52.34 ms | **3.18x** |
| `cuenv ./schema/` | 26.83 ms | **18.70 ms** | 64.90 ms | **3.47x** |

**Criterion `cue_baseline` (`--bench` profile):**

| Target | `rscue_eval` (in-process) | `rscue_cli` (binary) | Go `cue v0.18.0` | Speedup (`eval` / `cli`) |
| --- | ---: | ---: | ---: | --- |
| `intar-dev:.` | **113.73 ms** | **160.02 ms** | 415.12 ms | **3.65x** / **2.59x** |
| `rawkode-academy:.` | **8.81 ms** | **18.34 ms** | 55.33 ms | **6.28x** / **3.02x** |
| `rawkode-academy:./projects/rawkode.academy/` | **9.03 ms** | **18.74 ms** | 57.76 ms | **6.40x** / **3.08x** |
| `cuenv:./examples/ci-aws-secrets/` | **6.72 ms** | **15.59 ms** | 52.17 ms | **7.77x** / **3.35x** |

**`cue-lang/cue` issue scaling suites (`cue_issues_perf`, `vet -c=false`, 3-run median in-process / 5-run median CLI):**

| Scenario | Depth | `rscue-evaluator` | `rscue-cli` | Go `cue v0.18.0` | Speedup (`eval` / `cli`) |
| --- | ---: | ---: | ---: | ---: | --- |
| `#4512` `fanin` | 4 → 40 | 0.23 → **1.62 ms** | 5.15 → **7.53 ms** | 9.80 → 12.96 ms | **8.00x** / **1.72x** (d=40) |
| `#4512` `embedded` | 4 → 40 | 0.42 → **2.06 ms** | 5.07 → **8.96 ms** | 11.61 → 13.09 ms | **6.35x** / **1.46x** (d=40) |
| `#4512` `union` | 4 → 30 | 1.28 → **6.58 ms** | 6.73 → **17.86 ms** | 19.87 → 661.84 ms | **100.6x** / **37.1x** (d=30) |
| `#4513` `forward` | 8 → 50 | 0.79 → **7.67 ms** | 6.08 → **15.39 ms** | 11.27 → 17.00 ms | **2.22x** / **1.10x** (d=50) |
| `#4513` `reverse` | 8 → 50 | 0.83 → **6.82 ms** | 5.85 → **12.35 ms** | 10.53 → 14.19 ms | **2.08x** / **1.15x** (d=50) |
| `#4540` `inline` | 4 / 8 / 100 | 0.19 / 0.25 / **2.29 ms** | 5.23 / 5.13 / **9.46 ms** | 29.03 / >2000ms TO | **>873x** / **>211x** (d=100) |
| `#4540` `inline-rev` | 4 / 8 / 100 | 0.19 / 0.30 / **4.06 ms** | 4.97 / 5.04 / **10.82 ms** | 24.03 / >2000ms TO | **>492x** / **>184x** (d=100) |
| `#4540` `named` | 4 → 100 | 0.18 → **2.28 ms** | 5.01 → **8.64 ms** | 10.09 → 16.65 ms | **7.30x** / **1.93x** (d=100) |
| `#4548` `let`-conflicts | 11 cases | **11 / 11 rejected** | **11 / 11 rejected** | 5 / 11 rejected (6 silent pass bugs) | Spec parity preserved |

## 5. Release & Crates.io Publishing

- [`.github/workflows/publish.yml`](.github/workflows/publish.yml) publishes the 8 workspace crates (`rscue-core`, `rscue-parser`, `rscue-export`, `rscue-stdlib`, `rscue-hir`, `rscue-loader`, `rscue-evaluator`, `rscue-cli`) in topological dependency order via `cargo publish --workspace --locked` (`rscue-conformance` has `publish = false`).
- **Triggers**:
  - `release: types: [published]`: tag `vX.Y.Z` must match `[workspace.package].version` in `Cargo.toml`.
  - `workflow_dispatch`: `dry_run: true` (default) runs `verify` (`cargo clippy`, `cargo test --workspace`, `cargo publish --workspace --dry-run --locked`) without uploading.
- **Versioning policy**: `0.<cue-minor>.<rscue-patch>` tracks CUE's minor language line (`0.18.x` tracks CUE `v0.18`). Patch releases (`0.18.1`, `0.18.2`, ...) increment monotonically for both `rscue` fixes and upstream CUE `v0.18.y` parity updates (updating `LANGUAGE_VERSION` in [`crates/loader/src/cueversion.rs`](crates/loader/src/cueversion.rs) when targeting a new upstream patch), and minor bumps (`0.19.0`) align with targeting CUE `v0.19`.
- **Version bumps**: update `[workspace.package].version` and all 7 internal entries under `[workspace.dependencies]` in root `Cargo.toml`, refresh `Cargo.lock` (`cargo check --workspace`), and validate with `cargo publish --workspace --dry-run --locked -j 1`.
- **Repeated dry runs** can reuse an older unpacked dependency from Cargo's
  temporary registry if its version stayed the same. If a packaged crate
  reports a missing item that exists in the checkout, use a fresh target
  directory to verify the new archives together. On Linux or macOS, run
  `CARGO_TARGET_DIR="$(mktemp -d)" cargo publish --workspace --dry-run --locked -j 1`.
- **OIDC Trusted Publishing**:
  1. Initial `0.18.0` crates (aligned with targeted CUE `v0.18.0`) must be published once locally (`cargo publish --workspace --locked`) so crates.io entries exist.
  2. Configure Trusted Publishing on each of the 8 crates on crates.io (`rawkode/rscue`, workflow `publish.yml`, environment `crates-io`) and create GitHub environment `crates-io`.
  3. `publish.yml` uses `rust-lang/crates-io-auth-action@v1` (`id-token: write`) with no static `CARGO_REGISTRY_TOKEN` secret.
