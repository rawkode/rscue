# rscue 0.18.1 release notes

This candidate targets CUE v0.18.0 and requires Rust 1.100 or newer.
The project tracks the CUE minor version in the Rust version number.
**This upgrade includes source-breaking Rust API changes.** Keep the
workspace crates at the same version when migrating. See the checklist below.

## What changes for CUE users

- Fetch public modules over HTTPS using the system trust store. Use
  `rscue login` for registries, reuse Docker credentials and share a CUE
  module cache across concurrent processes. The [module guide](modules.md)
  includes a pinned Kubernetes example, offline replay and private routing.
- Use `mod init`, `get`, `tidy`, `edit`, `fix`, `resolve`, `rename`, `upgrade`,
  `mirror`, `publish` and `registry` for module maintenance. The last command
  starts a temporary in-memory registry on loopback by default.
- Validate with `matchN` and `matchIf`. Each candidate schema is checked
  independently. Partial checks remain visible in CUE output. `vet` can
  reuse one compiled schema across independent JSONL records.
- Use `fmt`, `def`, `trim`, `fix`, `import` and `get go` for source maintenance.
  Review diffs before committing changes, especially after a language upgrade.
  `trim` compares results with the current defaults and build settings.
- Convert TOML and binary data, import JSON Schema, OpenAPI and Protobuf
  definitions and emit OpenAPI schemas. New library functionality includes
  HMAC, Ed25519 verification, tabwriter and additional math functions.
- Start [a language server or workflow](cli.md). Run `cmd` only on trusted
  inputs. Tasks can modify the filesystem, start programs and access the
  network. Importing a task schema during ordinary evaluation runs no tasks.

The CLI checks unused imports, aliases, bindings and build tags. Standalone
CUE files use the v0.18.0 dialect, including the new rules for aliases and
explicit opening. Check the language version in `cue.mod/module.cue` before
migrating older files. Output files are protected against accidental
overwrites. Use `-f` with `eval` or `export` when replacing existing output.

## Rust migration checklist

1. Update the Rust toolchain and all direct `rscue-*` dependencies together.
   Check the resolved versions with `cargo tree`. A partial update can
   leave 0.18.0 code matching an older set of enum variants against newer
   types. In local build checks, the published 0.18.0 CLI, evaluator, export,
   HIR and standard library crates failed to compile against the new libraries.
   Keep a known working lockfile until the upgrade builds and tests.
2. Construct options using `..Default::default()` or the builders. For CLI
   language behavior, set `EvalOptions::fallback_language_version` to
   `Some("v0.18.0".into())` and `check_unused` to `true`. The library keeps
   permissive defaults. Use `eval_loaded_with_fs` to retain the filesystem
   used for package loading and embeds.
3. For batches, use `CueEvaluator::compile_schema`, inspect diagnostics,
   then call `CompiledSchema::with_session` and `SchemaSession::validate`.
   [Session tests](../crates/cli/tests/session.rs) include examples.
   Check concreteness separately from `has_errors()`.
4. Use `ValueView::struct_field_ref` to borrow field information and
   `FieldInfo::presence` for optional or required fields. Use
   `BottomData::new` and `as_info()` to preserve the additional context for
   paths, related spans and alternative failures. Diagnostics can carry a
   value path for input location mapping. Construct internal errors with
   `BottomPayload::new`. Its `is_custom` field distinguishes a call to
   `error(message)` from a bottom literal.
5. Review exhaustive matches on `BoundOp` (equality), `ExportFormat` and
   `AnyExporter` (TOML and binary), `EvalNode` (deferred expressions and
   struct diagnostics), `ArenaView` (shared validators and bottom details)
   and `CloseMode` (including `CloseCall` for a single application of `close`).
   AST and HIR list and slice nodes carry `open_by_default`. HIR references
   and universe symbols also cover `self`, `matchN`, `matchIf` and `__closeAll`.
6. Implement `ValueView::pending_fields` to return the diagnostic when a
   guard or a computed label is unresolved. The default implementation of
   `struct_has_pending_fields` derives its answer from that method. Known
   fields remain selectable while data export waits for a complete field set.
7. Module source kinds are represented by `SourceKind`. Use `as_str()` at
   text boundaries. Use `rscue_loader::semver::is_valid` for version checks.
   The `memory-registry` feature enables the reusable local registry. The
   `schema` feature of `rscue-export` enables schema output.

## Verification and limits

[Conformance results](../AGENTS.md#4-recorded-differential--benchmark-baselines)
distinguish export comparisons from exit status and compile-only checks.
Two upstream evaluation archives have known export differences. A selector
such as `-e x.a` can also succeed despite a conflicting sibling `x._b`.
This follows the intended behavior in [CUE issue 3930](https://github.com/cue-lang/cue/issues/3930).
Selecting the entire `x` still reports the conflict.

A field selected from a definition retains its restrictions, as specified
in [Definitions and hidden fields](https://github.com/cue-lang/cue/blob/81b90d2963ed1d60b99306e45507fe6d73f37bb5/doc/ref/spec.md#definitions-and-hidden-fields).
For example, rscue rejects `extra` in the following input. Go CUE v0.18.0
accepts it after the intermediate unification with `{}`.

```cue
#Meta: meta: {name: "x"}
m: #Meta & {}
v: m.meta & {extra: 1}
```

Use `m.meta...` to open the selected value explicitly. Generated source,
diagnostics, recursive schemas and default selection in nested disjunctions
can also differ from Go CUE. Support for experimental user-defined functions
and named arguments is incomplete. Use project-specific tests for schema conversion.
The [CLI guide](cli.md) covers Go build constraints, workflow ordering and
editor diagnostics for remote imports.
