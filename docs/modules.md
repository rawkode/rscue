# CUE modules and registries

The CLI and the Rust loader use the same module resolver. Imports in a module use
the requirements in `cue.mod/module.cue`, including transitive requirements and
the selected default major version. Use `rscue mod get` to change a dependency,
or `rscue mod tidy` to find dependencies required by source files.

## Try a Kubernetes schema

In an empty directory, run these commands with network access. The first
command creates `cue.mod/module.cue`. The dependency version is pinned so the
example also works with a warm cache.

```sh
rscue mod init example.org/probe
rscue mod get cue.dev/x/k8s.io@v0.13.0
cat > pod.cue <<'CUE'
package probe

import (
    "cue.dev/x/k8s.io/api/core/v1"
    "cue.dev/x/k8s.io/apimachinery/pkg/util/intstr"
)

ports: [intstr.#IntOrString & 8080, intstr.#IntOrString & "http"]
pod: v1.#Pod & {
    apiVersion: "v1"
    kind: "Pod"
    metadata: name: "demo"
    spec: containers: [{
        name: "web"
        image: "nginx"
        ports: [{containerPort: 8080}]
    }]
}
CUE
rscue mod tidy
rscue vet -c .
rscue export -e ports .
CUE_REGISTRY=none rscue export -e pod.kind .
```

The last two commands print `[8080, "http"]` and `"Pod"`. Replacing
`"http"` with `false` violates `#IntOrString`'s `matchN` constraint.
The [registry test](../crates/cli/tests/central_registry.rs) starts from a
fresh cache, compares the online and offline exports and checks invalid inputs.
[CI](../.github/workflows/ci.yml) reports this check on pull requests and
requires a pass when run manually. A registry outage can affect the result.

## Choose where imports come from

With `CUE_REGISTRY` unset, public modules use `registry.cue.works` over HTTPS.
`rscue mod resolve` prints the registry reference selected by the current
configuration. It does not check whether the tag exists.

```sh
rscue mod resolve cue.dev/x/k8s.io@v0.13.0
# registry.cue.works/cue.dev/x/k8s.io:v0.13.0
```

Set `CUE_REGISTRY` to a host and optional repository prefix, or use a
comma-separated list of `module-prefix=registry` entries followed by a default.
A default of `none` disables network fallback. Both `simple:` and a bare
routing string work. For additional settings, supply CUE or JSON with
`file:/path/to/registries.cue` or `inline:`. The loader also accepts
`configuration:` as an alias for `file:`. Use `file:` for configurations shared
with Go CUE v0.18.0.

```cue
moduleRegistries: "example.org": {
    registry: "registry.example.org/cue"
    stripPrefix: true
}
defaultRegistry: registry: "none"
```

With this configuration, `rscue mod resolve example.org/config@v0.1.0` prints
`registry.example.org/cue/config:v0.1.0`. The
[configuration tests](../crates/loader/tests/registry_config.rs) cover path
encoding, tag prefixes and the `+secure` and `+insecure` transport settings.

## Authentication and cache

HTTPS requests use the platform trust store. Use `rscue login` to authorize a
registry with a device flow. Credentials in the CUE configuration directory's
`logins.json` support access and refresh tokens. The client also reads
Docker's `config.json` from `DOCKER_CONFIG` or `~/.docker`, including `auths`,
`credsStore` and per-host `credHelpers`. Credential helpers are executables.
Use trusted configuration files and a trusted search path.

Set `CUE_CACHE_DIR` to isolate the cache or leave it unset to use the OS cache
location. The module cache lives under `mod/download` and `mod/extract`.
Downloads verify manifest and layer digests. Processes coordinate with
per-version file locks. A `.partial` marker prevents another reader from
using an interrupted extraction. Like Go CUE v0.18.0, the loader caches
`.mod` and `.zip` files. It does not require Go language module cache sidecars
such as `.info` or `.ziphash`.

For an offline build, fetch and evaluate the packages once with the intended
versions and cache directory. Then run with `CUE_REGISTRY=none`. An uncached
dependency will still need to be supplied through the cache, a local
replacement, or a vendored package under `cue.mod`.

To move a cache between machines, copy `mod/download` under the destination
`CUE_CACHE_DIR` after downloads finish. Keep the directory structure intact.
Both rscue and Go CUE v0.18.0 can rebuild `mod/extract` from the downloaded
files. A pinned export can leave only a `.zip` in the cache. The
[registry round trip](../crates/cli/tests/mod_registry.rs) checks that each
CLI can read the other tool's archive offline. Run `mod get` and `mod tidy`
online first if you also need dependency metadata.

## Maintain and publish a module

| Command | Purpose |
| --- | --- |
| `mod init`, `mod edit`, `mod fix` | Create, edit or repair module metadata. |
| `mod get`, `mod tidy`, `mod tidy --check` | Select versions, reconcile imports or check for required changes. |
| `mod rename` | Rewrite the module path and local imports. |
| `mod upgrade` | Rewrite source for a newer CUE language version and update the module file. |
| `mod resolve`, `mod resolve --deps` | Inspect registry routing. |
| `mod publish --dry-run`, `mod mirror --dry-run` | Inspect publication or copying before writing to a registry. |
| `mod registry 127.0.0.1:8080` | Start a temporary in-memory OCI registry for tests. |

Review source migrations in version control. `mod upgrade --force` permits a
partial migration. For local registry experiments, leave the server running
and set `CUE_REGISTRY=127.0.0.1:8080` in a second terminal. The scratch
registry has no authentication. Its contents disappear when it stops.

## Embed the loader

The [loader crate](../crates/loader/src/lib.rs) exports `CueRegistryConfig`,
`CueCacheLayout`, `CuePackageLoader` and `UreqOciRegistryClient`. Use
`OfflineRegistryClient` when remote access is disabled.

- `CueModFileParser` and `ModuleFile` read and format module files.
- `modedit::edit_module_files` applies `ModuleEdit` operations.
- `modload::CacheRegistry` implements `modload::Registry` for version listing,
  fetching source and reading module requirements.
- `modload::update_versions`, `modload::tidy` and `modload::check_tidy` operate on
  requirements.
- `publish::put_module` and `mirror::mirror` support registry writes. Use the
  `memory-registry` feature for a local test backend.
