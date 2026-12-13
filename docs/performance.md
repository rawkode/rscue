# Release benchmarks

These measurements compare rscue `675c35d` with the earlier Rust build
`fa1cf61` and Go CUE v0.18.0. Each sample starts a new CLI process.
All times are in milliseconds and include startup. Memory is peak
resident set size (RSS) in MiB. Lower values are better for both.
A ratio divides the comparison time by the candidate time, so a ratio
above 1 means the candidate finished sooner.

## Project exports

Each command ran `export --out json` from the checkout root with a warm
module cache and `CUE_REGISTRY=none`. Each time is the median of nine
runs. The runner rotates the first binary on every round. It checks
every document against Go CUE, preserving document and array order,
distinguishing booleans from numbers and ignoring object key order.
The runner parses and compares JSON after stopping the timer.

| Project and package | Roots | `fa1cf61` | Candidate | Go CUE | Go / candidate |
| --- | ---: | ---: | ---: | ---: | ---: |
| cuenv `./schema` | 1 | 25.34 | 18.04 | 86.07 | 4.77× |
| cuenv `./examples/ci-aws-secrets` | 1 | 18.61 | 15.67 | 50.23 | 3.21× |
| intar-dev `.` | 1 | Different output | 108.48 | 702.69 | 6.48× |
| intar-dev `./ci` | 1 | 73.52 | 74.40 | 404.55 | 5.44× |
| rawkode-academy `.:cuenv` | 1 | 19.20 | 19.67 | 74.93 | 3.81× |
| rawkode-academy `./projects/rawkode.academy/website` | 1 | 42.55 | 38.58 | 191.30 | 4.96× |
| rawkode-academy `./projects/rawkode.academy/platform/courses` | 1 | Rejected | 39.61 | 144.85 | 3.66× |
| rawkode-academy `./projects/tartan` | 1 | 24.24 | 24.59 | 187.18 | 7.61× |
| rawkode-academy `./projects/rawkode.academy/...` | 55 | Rejected | 236.00 | 8,385.25 | 35.53× |

The earlier Rust build emitted different workflow contents for Intar's
`ci.yml` and `release.yml`. It also rejected `ci.providers` in the courses
project and the 55-root export. Those runs have no reported time. The
candidate matched Go CUE on all nine workloads. On the six exports
where both Rust builds passed, the candidate finished sooner in three.
The remaining three took between 0.35 and 0.88 ms longer.

## Validation and evaluation

The JSONL, session and trim scripts alternate the binaries across five
runs and report a median. Each table shows the median of three batches,
with the starting order reversed for the middle batch. Time and peak
RSS are aggregated separately. The longer paired run below reports
its own medians. Small differences can reflect scheduling and
startup variation.

### JSONL validation

`vet` checks a string and a nonnegative integer in each row. The inline
schema is a top-level struct. The named schema uses `-d '#Row'`.

| Schema and rows | Old ms | New ms | Old / new | Old MiB | New MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| `inline-1000` | 31.2 | 16.9 | 1.85× | 17.6 | 18.3 |
| `inline-10000` | 291.6 | 137.2 | 2.13× | 29.6 | 18.3 |
| `named-1000` | 80.4 | 32.1 | 2.50× | 17.7 | 20.4 |
| `named-10000` | 352.5 | 90.3 | 3.90× | 29.7 | 20.5 |

### Session workloads

The schema tests validate 1,000 rows with the schema padded to the
specified byte length. The root tests export a tree of packages. The
selection tests use `-e x` on the same tree. The invalid test expects an
error across 512 roots. Chain and cycle exercise field ordering across
two files. The other workloads test shared conditions, list uniqueness
and structured embeds. The runner checks a complete export before timing
each successful export workload and verifies exit status on every run.

| Workload | Old ms | New ms | Old / new | Old MiB | New MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| `schema-1024` | 30.5 | 14.7 | 2.07× | 17.5 | 18.5 |
| `schema-1025` | 235.8 | 14.9 | 15.83× | 17.5 | 18.5 |
| `schema-4096` | 205.6 | 14.8 | 13.89× | 19.6 | 20.4 |
| `roots-32` | 17.0 | 15.5 | 1.10× | 47.9 | 38.3 |
| `select-32` | 84.0 | 18.9 | 4.44× | 25.8 | 36.4 |
| `roots-64` | 26.0 | 24.6 | 1.06× | 47.6 | 44.4 |
| `select-64` | 230.2 | 20.0 | 11.51× | 31.6 | 44.6 |
| `roots-128` | 35.8 | 36.6 | 0.98× | 57.9 | 54.5 |
| `select-128` | 861.0 | 31.6 | 27.25× | 39.8 | 48.7 |
| `invalid-512` | 67.4 | 37.2 | 1.81× | 104.0 | 44.1 |
| `chain-10000` | 37.3 | 39.1 | 0.95× | 73.5 | 72.1 |
| `cycle-10000` | 53.9 | 67.9 | 0.79× | 89.4 | 84.1 |
| `shared-condition-1024` | 59.2 | 25.0 | 2.37× | 59.6 | 56.0 |
| `unique-numbers-1024` | 46.9 | 13.9 | 3.37× | 26.1 | 32.8 |
| `unique-records-512` | 56.1 | 13.5 | 4.16× | 32.1 | 34.8 |
| `embed-json-1000` | 20.9 | 25.0 | 0.84× | 40.1 | 45.0 |
| `embed-yaml-1000` | 23.1 | 30.4 | 0.76× | 40.1 | 43.0 |

### Longer runs

A separate run alternated binary order across 32 pairs per workload. The
table reports median elapsed time, median CPU time (user plus system)
and how often the candidate finished first. Parallel workers contribute
to CPU time even when their work overlaps. Each pair uses the same input.
For export workloads, a successful output check warms the filesystem cache.

| Workload | Old elapsed | New elapsed | Faster runs | Old CPU | New CPU | Lower CPU runs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `schema-1024` | 32.2 | 13.9 | 32/32 | 31.7 | 12.1 | 32/32 |
| `schema-1025` | 219.5 | 14.9 | 32/32 | 111.3 | 11.5 | 32/32 |
| `schema-4096` | 240.9 | 16.4 | 32/32 | 119.5 | 12.8 | 32/32 |
| `roots-32` | 18.6 | 16.4 | 21/32 | 24.6 | 17.7 | 25/32 |
| `select-32` | 63.2 | 14.5 | 32/32 | 54.8 | 15.5 | 32/32 |
| `roots-64` | 21.7 | 21.5 | 19/32 | 31.7 | 23.4 | 29/32 |
| `select-64` | 269.1 | 21.7 | 32/32 | 234.7 | 24.7 | 32/32 |
| `roots-128` | 35.8 | 38.6 | 18/32 | 53.4 | 40.8 | 25/32 |
| `select-128` | 783.4 | 36.1 | 32/32 | 738.4 | 41.8 | 32/32 |
| `invalid-512` | 66.2 | 35.6 | 28/32 | 109.0 | 41.9 | 32/32 |
| `chain-10000` | 37.1 | 35.4 | 19/32 | 34.5 | 33.2 | 19/32 |
| `cycle-10000` | 50.2 | 48.0 | 20/32 | 46.7 | 44.6 | 19/32 |
| `shared-condition-1024` | 66.8 | 26.1 | 31/32 | 67.4 | 24.2 | 31/32 |
| `unique-numbers-1024` | 45.6 | 11.6 | 32/32 | 41.9 | 10.1 | 32/32 |
| `unique-records-512` | 55.6 | 13.3 | 32/32 | 52.3 | 10.6 | 32/32 |
| `embed-json-1000` | 31.7 | 29.1 | 17/32 | 31.3 | 27.8 | 18/32 |
| `embed-yaml-1000` | 32.9 | 25.6 | 14/32 | 32.0 | 24.4 | 14/32 |

The largest consistent gains came from selecting a field across many
packages and validating against the same schema repeatedly. Selecting
one field across 128 packages was faster in every pair, though its median
peak RSS rose from 39.8 to 48.5 MiB. For 512 invalid packages, median peak
RSS fell from 100.9 to 44.1 MiB.

Full exports showed more variation. At 128 packages the candidate was
faster in 18 pairs but had a higher overall median elapsed time, 38.6 ms
against 35.8 ms. Its median CPU time fell from 53.4 to 40.8 ms and median
peak RSS fell from 57.9 to 54.3 MiB. Comparing two medians and counting
pairwise wins can give different answers because they group samples
differently.

The relative times for field ordering and embeds changed between the
short and long runs. The candidate used more memory on every paired
embed run. It retains input locations for validation errors. Median peak
RSS rose from 40.1 to 45.1 MiB for JSON and from 40.2 to 43.0 MiB for YAML.

### Trimming

Each service has two redundant defaults. The runner checks the remaining
field count and exports the trimmed result to verify the values.
Only the `trim` invocation is timed. The earlier Rust build lacks `trim`.

| Services | Candidate ms | Go CUE ms | Go / candidate |
| --- | ---: | ---: | ---: |
| 16 | 12.49 | 27.36 | 2.19× |
| 64 | 18.50 | 40.26 | 2.18× |
| 128 | 38.94 | 88.93 | 2.28× |

## Reproduce

The Linux x86-64 host had a four-CPU quota on an Intel Xeon Platinum
8573C. Both Rust builds used rustc 1.100.0 and the workspace release
profile. Go CUE v0.18.0 was built with Go 1.27.4. The environment set
`GOMAXPROCS=2`. No other builds were running during measurement.

Use the [Milestone A checkouts](../AGENTS.md#milestone-a) and populate
their CUE module cache before disabling the registry. Set `CUE_FIXTURES_DIR`
to the parent directory of the checkouts and `CUE_CACHE_DIR` to the
populated cache. Set `CUE_BIN` to the absolute path to the Go CUE executable.
From the repository root, run the following in Bash.

```bash
set -eu
work=$(mktemp -d)
git worktree add --detach "$work/baseline" fa1cf61
cargo build --locked --release -p rscue-cli \
  --manifest-path "$work/baseline/Cargo.toml" --target-dir "$work/target"
old="$work/target/release/rscue"
cargo build --locked --release -p rscue-cli
new="$PWD/target/release/rscue"
export CUE_REGISTRY=none GOMAXPROCS=2

for bench in session vet trim; do
  for round in 1 2 3; do
    pair=("$old" "$new")
    if [[ "$bench" == trim ]]; then pair=("$new" "$CUE_BIN"); fi
    if [[ "$round" == 2 ]]; then pair=("${pair[1]}" "${pair[0]}"); fi
    python3 "scripts/bench_$bench.py" "${pair[@]}"
  done
done

git worktree remove "$work/baseline"
python3 scripts/bench_session.py --runs 32 --samples "$work/samples.json" "$old" "$new"
python3 scripts/bench_projects.py --runs 9 "$CUE_BIN" "$new" "$old"
```

Use `--case roots-128` with `bench_session.py` to rerun one workload.
The last command exits with a failure if any binary fails an output
check. Omit `"$old"` for a pass/fail check of the candidate against Go CUE.
