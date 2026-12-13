# Working with rscue

## Validate data against a definition

Start in an empty directory. This module uses a port number or a named
service. The `!` on a field requires it to be present in the input.

```sh
rscue mod init example.org/shop
cat >schema.cue <<'CUE'
package shop

#App: {
    name!: string
    port!: matchN(1, [int & >=1 & <=65535, "http" | "https"])
    tls:   *false | bool
}

app: #App & {
    name: "shop"
    port: 8080
    tls:  false
}
CUE

printf '%s\n' '{"name":"shop","port":"https"}' >app.json
rscue vet -d '#App' schema.cue app.json
```

A successful `vet` is silent. Try changing the JSON port to `true`. The
command exits unsuccessfully because neither alternative accepts a boolean.
`matchN` checks how many of its schemas match. `matchIf(condition, then,
else)` chooses a schema based on whether the input satisfies the condition.
The checks do not add fields from the test schemas to the input.

```sh
rscue def -e '#App' schema.cue
rscue eval -e app.name -e app.port .
rscue export -e app --out toml .
```

`def` keeps the constraints. `eval` prints the two selected values with a
comment identifying each expression. The TOML export is concrete.

```toml
name = 'shop'
port = 8080
tls = false
```

For a stream of independent JSON objects, put one object on each line of
`apps.jsonl` and run `rscue vet -d '#App' schema.cue apps.jsonl`. The CLI
reuses the compiled schema when possible. Invalid records retain diagnostic
sources, so a stream containing many errors uses more memory. JSON, YAML
and TOML inputs are decoded as whole files. Use `-c=false` when you intend
to validate a partial instance and `-c` to report individual incomplete fields.

### Check list membership and uniqueness

Use a direct call to ask about the current values. For example,
`list.UniqueItems([1, 1.0])` returns `false`. As a constraint,
`list.UniqueItems()` can wait for more data when matching values can
still change. Here the two records become distinct after adding a zone.

```sh
cat >items.cue <<'CUE'
import "list"

_pair: [{id: 1}, {id: 1}] & list.UniqueItems()
items: _pair & [{zone: "west"}, {zone: "east"}]
items: list.Contains({id: 1, zone: "east"})
CUE
rscue vet -c items.cue
rscue export -e items items.cue
```

`list.UniqueItems` compares regular fields, ignoring their order.
`list.Contains` also compares definitions and hidden fields. Both skip
optional fields. Distinct `list.Contains` constraints on a field report
each missing value. Use `list.MatchN(>0, {id: 1})` to match a partial schema
when the full record is unknown.

### Validate encoded strings

The JSON and YAML validators use the original CUE constraints, including
optional fields, recursive definitions, patterns and references between fields.
You can call a validator with the data and schema, or constrain a field with
the one-argument form.

```sh
cat >encoded.cue <<'CUE'
import "encoding/json"
import "encoding/yaml"

#Point:  {x!: int, y: int, name?: string}
ok:      json.Validate(#"{"x":1}"#, #Point)
stream:  yaml.Validate(#Point)
stream:  "x: 1\ny: 2\n---\nx: 3\ny: 4"
partial: yaml.ValidatePartial("x: 1", #Point)
CUE
rscue export encoded.cue
```

| Schema against `{}` | `json.Validate` | `yaml.Validate` | `yaml.ValidatePartial` |
| --- | --- | --- | --- |
| `{x: int}` | Pass | Fail | Pass |
| `{x!: int}` | Fail on export | Fail | Pass |
| `{x?: int}` | Pass | Pass | Pass |
| `{x: *1 \| int}` | Pass | Pass | Pass |

YAML checks every document in a stream. The partial form still rejects a
supplied value with the wrong type. Use `export` or `vet -c` to catch
outstanding requirements after evaluation.

## Restrict input and output forms

Use `data:` to check a CUE file for references, definitions and expressions
before evaluation. `graph:` and `dag:` allow references. `schema:` restores
the normal input rules. A qualifier applies to the following files until the
next qualifier. For an extensionless CUE file, specify the encoding too.

```sh
printf '%s\n' 'port: 8080' >settings
rscue eval cue+data: settings
printf '%s\n' 'port: 8080' 'copy: port' >references.cue
rscue eval graph: references.cue
rscue def --out graph references.cue
rscue export --out json+data references.cue
```

For CUE output, `def --out graph` resolves references and omits definitions.
`def --out schema` retains them. `export` accepts the CUE data form, while
`eval` has its own output form. The encoding can also come from an output
filename, as in `rscue export -o data:settings.json references.cue`.

## Read and write Protobuf JSON

Use `pb:` before a JSON or YAML file to interpret its values using the
CUE schema. For a file with no extension or for standard input, use
`json+pb:` or `yaml+pb:`. Select a definition with `-d` if needed.

```sh
cat >message.cue <<'CUE'
#Message: {
	id:    uint64 @protobuf(1,uint64)
	body:  bytes  @protobuf(2,bytes)
	count: int32  @protobuf(3,int32)
}
CUE
printf '%s\n' '{"id":"9007199254740993","body":"_w","count":"4"}' >message.json
rscue vet -d '#Message' message.cue pb: message.json
rscue export -d '#Message' message.cue pb: message.json --out json+pb
```

The decoder checks `id` and `count` as integers and accepts URL-safe or
standard base64 with or without padding for `body`. The output contains
`"id": "9007199254740993"`, `"body": "/w=="` and `"count": 4`. The
`@protobuf` annotation controls which integers are quoted for output.
Omit `--out json+pb` to export plain JSON with a numeric ID.

For record streams, use `jsonl+pb:` or multi-document YAML. With `--list`,
provide a schema with an open list element such as `[...#Message]`.
Without `pb:`, strings remain strings and ordinary CUE type checks apply.
Raw binary Protobuf messages are unsupported. To convert `.proto` schema
files, use `rscue import`.

## Inspect changes before writing

```sh
rscue fmt -d schema.cue
rscue fmt schema.cue
rscue fmt --check .
rscue trim -n --trace schema.cue
rscue import -p shop -o - app.json
```

`fmt -d` prints the proposed diff. `fmt --check` returns a nonzero exit
status when a file needs formatting. In this example `trim` can remove
`tls: false` from `app` because the default already supplies it. Trimming
checks the evaluated roots with their current defaults. Future changes to
constraints or defaults can change the effect of a removal.

Use `import --dry-run` to list target files, or `-o -` for stdout. You can
also import JSON Schema, OpenAPI or Protobuf definitions. Use the explicit
`json:` or `yaml:` qualifier before a filename to treat a schema-shaped
document as data. When combining inputs, `--list` collects records and
`-l` places them under computed paths. `--with-context` makes record and
file information available to the path expression.

`fix` rewrites CUE source for newer language features. For a whole-module
migration, use [mod upgrade](modules.md) and review the resulting diff.
`get go` generates definitions from Go packages. It uses `go list` for
package selection when a Go toolchain is available. Set `RSCUE_GO_BIN`
to the Go executable to select one. An empty value requests local and
vendored discovery only. This fallback cannot reproduce every Go build
constraint. The converter reads declarations and tags and does not
implement a full Go type checker.

## Generate CUE from Kubernetes CRDs

Run `get crd` in a directory reserved for generated packages. Each version
gets its own directory and each resource gets a file named for its singular
name. Running the command again replaces existing files at those paths.

```sh
mkdir -p generated
cd generated
rscue get crd yaml: - <<'YAML'
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
spec:
  group: example.org
  scope: Namespaced
  names: {kind: Widget, plural: widgets, singular: widget}
  versions:
    - name: v1
      served: true
      storage: true
      schema:
        openAPIV3Schema:
          type: object
          required: [spec]
          properties:
            spec:
              type: object
              required: [replicas]
              properties:
                replicas: {type: integer, minimum: 1}
YAML
rscue vet -c -d '#Widget' v1/widget.cue yaml: - <<'YAML'
apiVersion: example.org/v1
kind: Widget
metadata: {name: demo, namespace: default}
spec: {replicas: 2}
YAML
```

The command reads individual YAML or JSON files, including streams with
other Kubernetes objects. Use `--group example.org` to select one API group
from a mixed input. Generated definitions check the resource kind, API
version, required metadata and structural schema. Namespaced resources
require `metadata.namespace`. The converter recognizes embedded resources,
integer-or-string fields and maps that preserve unknown fields. It does
not evaluate CEL rules in `x-kubernetes-validations`. Keep server-side
validation enabled.

## Read configuration files and build variables

Run the command inside the module. The CLI uses the working directory's
module for local imports and language rules, even for a source file named
by path. For example, a module declaring a version earlier than v0.17
requires commas between list elements. An explicit `./x` can select
package `x` in a directory with several active packages. Use `./x:y`
to choose package `y`. The patterns `.` and `./...` report ambiguity.

Embedding requires a file inside a declared module. Standard input has
no location for resolving an embed. Put the directive before the package
clause in each file that uses it.

```sh
mkdir -p config/regions
printf '%s\n' '{"port":8080}' >config/regions/dev.json
cat >build.cue <<'CUE'
@extern(embed)

package shop

environment: string @tag(env)
timestamp:   string @tag(time,var=now)
configs:     _      @embed(glob="config/**/*.json")
CUE
rscue export -t env=dev -T build.cue
rscue def -t env=dev -T build.cue
```

The exported `configs` object has a `config/regions/dev.json` field.
A glob is relative to the source file and skips nested modules. Use
`allowEmptyGlob` to accept an empty result. For one file, use
`@embed(file="config/regions/dev.json")`. JSON, YAML, TOML, text, binary and
JSON Lines inputs are supported. Use `type=toml` to read a TOML file with
a different extension. `def` includes the embedded data in its output.

For structured data, validation errors can point to the key or value in
the embedded file. A missing field can point to both the schema and the
containing object. Recursive globs and JSON Lines are rscue extensions.
rscue reads JSON Lines as a list. Go CUE v0.18.0 rejects a file containing
multiple streamed records in an embed.

`-t` supplies a build tag or an explicit field value. A typed tag such as
`port: int @tag(port,type=int)` takes `-t port=8080`. An unused tag is an
error. `-T` enables variables such as `now`, `rand`, `os`, `arch`, `cwd`,
`username` and `hostname`. Each variable is read once per evaluation and
shared across the selected package roots. Separate invocations can give
different timestamps or random values.

The CLI validates `CUE_EXPERIMENT` and `CUE_DEBUG` at startup. Use
`CUE_EXPERIMENT=formatv2=false` to select the older formatter and
`CUE_DEBUG=toolsflow` to trace workflow dependencies. Recognition of
other Go debug flags does not enable tracing of the Go evaluator.

## Export tagged YAML

The first argument of `@yaml` is reserved. Put a comma before `tag`.

```sh
cat >tags.cue <<'CUE'
package shop

stack: {
    name: "shop" @yaml(,tag="!Name")
    ref: {"Database", @yaml(,tag="!Ref")}
}
CUE
rscue export --out yaml -e stack tags.cue
rscue export --out yaml -e stack.ref tags.cue
```

The first export produces the following mapping.

```yaml
name: !Name shop
ref: !Ref Database
```

The second prints `!Ref Database`. A declaration inside a value travels
with that value through selection and references. A tag attached to a
field stays on the mapping entry. Selecting `stack.name` on its own
produces `shop`. On an entry with both tags, the field tag takes precedence.
JSON export ignores YAML tags.

## Preserve references when combining data and schemas

```sh
cat >constraints.cue <<'CUE'
package shop

#Widget: {model: string, revision: 2}
w: #Widget
CUE
printf '%s\n' '{"w":{"model":"radio"}}' >record.json
rscue def constraints.cue record.json
```

The result includes `w: #Widget & {model: "radio"}`. The schema still
supplies `revision`. An imported definition can similarly retain its import.
Use `--inline-imports` for a self-contained definition. For a selected field
with multiple contributions, `def` can emit its evaluated value to preserve
all the constraints together.

## Generate JSON Schema and OpenAPI

```sh
cat >catalog.cue <<'CUE'
#Port: int & >=1 & <=65535
#Server: {
    host: string
    port: #Port
    label?: string
}
CUE
rscue def --out jsonschema -e '#Server' catalog.cue
rscue export -o openapi+yaml:- -e '{#Endpoint: #Server}' catalog.cue
```

The first command produces a JSON Schema draft 2020-12 document. The
second creates an OpenAPI 3.0.0 document with `Endpoint`, `Server` and
`Port` under `components.schemas`. Use the same output qualifiers with
`eval`, `def` or `export`. JSON is the default encoding. To change it,
specify an encoding such as `+yaml` or `+cue` explicitly.

JSON Schema can express the value constraints on a referenced field, but
two fields that use the same schema can have different values. A CUE rule
like `b: a` can enforce equality. Validate against the original CUE when
you need this relationship. Computed field names, comprehensions and
arbitrary CUE functions can also prevent conversion.

## Run a workflow

Only run `cmd` on trusted CUE code. Tasks can start programs, perform file
operations and make HTTP requests with the user's permissions. A workflow
can have side effects even when a later task fails.

```sh
cat >hello_tool.cue <<'CUE'
package shop

import "tool/cli"

command: hello: print: cli.Print & {
    text: "hello \(app.name)"
}
CUE
rscue cmd hello .
```

The command prints `hello shop`. Task dependencies can be expressed through
references or `$after`. A task that needs a particular execution order
should declare the dependency explicitly. HTTP serving is limited to
loopback. Request trailers are unsupported.

## Connect an editor

Configure the editor to launch `rscue lsp` over standard input and output.
`rscue lsp serve` is equivalent. For a shared process on Unix, use
`rscue lsp --remote auto`. The automatic daemon exits after one idle
minute by default.

The server handles formatting, hover, completion, symbols, definitions,
references and rename. Navigation relies on static declarations. Review
edits involving dynamic labels or shadowed names. Diagnostics use open
buffers and local sibling files. Packages with unresolved external imports
can receive syntax diagnostics only. Run `rscue vet` against the module
to validate with its registry dependencies.
