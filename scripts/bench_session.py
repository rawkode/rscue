"""Linux release comparisons for schema size, root selection, validation and diagnostics."""
import argparse
import json
import os
from pathlib import Path
from statistics import median
from subprocess import PIPE, run
from tempfile import TemporaryDirectory
from time import perf_counter

from bench_projects import documents, equal


def measure(binary, args, expected):
    actions = [(os.POSIX_SPAWN_OPEN, fd, os.devnull, os.O_WRONLY, 0o600) for fd in (1, 2)]
    start = perf_counter()
    pid = os.posix_spawn(binary, [binary, *args], os.environ, file_actions=actions)
    _, status, usage = os.wait4(pid, 0)
    if os.waitstatus_to_exitcode(status) != expected:
        raise RuntimeError(f"unexpected exit status for {binary} {args}: {status}")
    return {
        "elapsed_ms": (perf_counter() - start) * 1000,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000,
        "peak_mib": usage.ru_maxrss / 1024,
    }


def compare(label, args, *, expected=0, output=None):
    if options.case and label not in options.case:
        return
    # Verify the full ordered stream once, outside the timed section. Convert
    # numbers to Decimal just as the project benchmark does for actual output.
    if args[0] == "export":
        if output is None:
            raise ValueError(f"missing expected output for {label}")
        reference = documents(json.dumps(output))[0]
        for binary in binaries:
            result = run([binary, *args], stdout=PIPE, check=True, timeout=90)
            if not equal(documents(result.stdout.decode()), reference):
                raise RuntimeError(f"{binary} produced an incorrect export for {label}")
    runs = {binary: [] for binary in binaries}
    for i in range(options.runs):
        start = i % len(binaries)
        for binary in binaries[start:] + binaries[:start]:
            runs[binary].append(measure(binary, args, expected))
    samples[label] = {str(binary): rows for binary, rows in runs.items()}
    for binary, rows in runs.items():
        elapsed = median(row["elapsed_ms"] for row in rows)
        peak = median(row["peak_mib"] for row in rows)
        print(label, binary, f"{elapsed:.1f} ms, {peak:.1f} MiB", flush=True)


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binaries", type=Path, nargs="+")
parser.add_argument("--runs", type=int, default=5, help="samples per binary and case")
parser.add_argument("--case", action="append", help="run only this workload label, repeat to select more")
parser.add_argument("--samples", type=Path, help="save elapsed time, CPU time and peak RSS as JSON")
options = parser.parse_args()
binaries = [path.resolve() for path in options.binaries]
if options.runs < 1:
    parser.error("--runs must be positive")
if len(set(binaries)) != len(binaries):
    parser.error("each binary must be distinct")
samples = {}
samples_path = options.samples.resolve() if options.samples else None

with TemporaryDirectory() as tmp:
    os.chdir(tmp)
    Path("data.jsonl").write_text('{"x":42}\n' * 1000)
    for size in (1024, 1025, 4096):
        Path("schema.cue").write_text("#Row: {x: int}\n//".ljust(size, "a"))
        compare(f"schema-{size}", ["vet", "-d", "#Row", "schema.cue", "data.jsonl"])
    fields = "".join(f"v{j}: {j}\n" for j in range(50))
    for i in range(128):
        sub = Path("tree", str(i))
        sub.mkdir(parents=True)
        (sub / "a.cue").write_text(f"package a\nx: {i}\n{fields}")
        if i + 1 in (32, 64, 128):
            order = sorted(range(i + 1), key=str)
            rows = [{"x": n, **{f"v{j}": j for j in range(50)}} for n in order]
            compare(f"roots-{i+1}", ["export", "./tree/..."], output=rows)
            compare(f"select-{i+1}", ["export", "-e", "x", "./tree/..."], output=order)
    for i in range(512):
        sub = Path("invalid", str(i))
        sub.mkdir(parents=True)
        (sub / "a.cue").write_text(f"package a\n__invalid{i}: 1\n")
    compare("invalid-512", ["vet", "./invalid/..."], expected=1)

    # Multi-file packages build a dependency graph for field order. The
    # reversed file puts every field in the same strongly connected component.
    width = 10_000
    labels = [f"x{i:05d}" for i in range(width)]
    Path("wide.cue").write_text("package w\n" + "".join(f"{x}: 1\n" for x in labels))
    Path("order.cue").write_text(f"package w\n{labels[-1]}: int\nlast: 2\n")
    wide = dict.fromkeys(labels, 1)
    compare(f"chain-{width}", ["export", "wide.cue", "order.cue"], output=[{**wide, "last": 2}])
    Path("order.cue").write_text("package w\n" + "".join(f"{x}: int\n" for x in reversed(labels)))
    compare(f"cycle-{width}", ["export", "wide.cue", "order.cue"], output=[wide])

    # All conditions depend on the same set of sibling comprehensions.
    # Put the writers first so the benchmark also runs on older evaluators.
    count = 1024
    Path("shared.cue").write_text(
        "gate: *false | bool\n"
        + "if true {gate: true}\n" * count
        + "".join(f"if gate {{out{i}: 1}}\n" for i in range(count))
    )
    enabled = {"gate": True, **{f"out{i}": 1 for i in range(count)}}
    compare(f"shared-condition-{count}", ["export", "shared.cue"], output=[enabled])

    # Direct calls let both versions check concrete records. Also verify
    # numeric equality and field order independently of the large input.
    for kind, values, duplicate in (
        ("numbers", list(range(1024)), 0.0),
        ("records", [{"n": i, "title": "item"} for i in range(512)], {"title": "item", "n": 0.0}),
    ):
        repeated = [*values[:8], duplicate]
        Path("items.cue").write_text(
            'import "list"\n'
            f"distinct: list.UniqueItems({json.dumps(values)})\n"
            f"repeated: list.UniqueItems({json.dumps(repeated)})\n"
        )
        compare(
            f"unique-{kind}-{len(values)}",
            ["export", "items.cue"],
            output=[{"distinct": True, "repeated": False}],
        )

    # Both decoders preserve positions for the same records. Verify every
    # value outside the timed region before measuring successful exports.
    Path("cue.mod").mkdir()
    Path("cue.mod/module.cue").write_text(
        'module: "example.org/bench"\nlanguage: version: "v0.18.0"\n'
    )
    records = [
        {"id": i, "label": f"item-{i}", "ok": True, "nested": {"items": [i, i + 1]}}
        for i in range(1000)
    ]
    Path("data.json").write_text(json.dumps(records))
    Path("data.yaml").write_text("".join(
        f"- id: {i}\n  label: item-{i}\n  ok: true\n  nested:\n    items: [{i}, {i + 1}]\n"
        for i in range(len(records))
    ))
    for suffix in ("json", "yaml"):
        Path("embed.cue").write_text(
            f'@extern(embed)\npackage bench\nrecords: _ @embed(file="data.{suffix}")\n'
        )
        compare(
            f"embed-{suffix}-{len(records)}",
            ["export", "embed.cue"],
            output=[{"records": records}],
        )

if missing := set(options.case or ()) - samples.keys():
    parser.error(f"unknown workloads: {', '.join(sorted(missing))}")
if samples_path:
    with samples_path.open("x") as stream:
        json.dump(samples, stream, indent=2)
        stream.write("\n")
