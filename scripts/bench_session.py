"""Linux release comparisons for schema size, root selection and diagnostic scaling."""
import os
from pathlib import Path
from statistics import median
import sys
from tempfile import TemporaryDirectory
from time import perf_counter


def measure(binary, args, expected):
    actions = [(os.POSIX_SPAWN_OPEN, fd, os.devnull, os.O_WRONLY, 0o600) for fd in (1, 2)]
    start = perf_counter()
    pid = os.posix_spawn(binary, [binary, *args], os.environ, file_actions=actions)
    _, status, usage = os.wait4(pid, 0)
    if os.waitstatus_to_exitcode(status) != expected:
        raise RuntimeError(f"unexpected exit status for {binary} {args}: {status}")
    return (perf_counter() - start) * 1000, usage.ru_maxrss / 1024


def compare(label, args, expected=0):
    runs = {binary: [] for binary in binaries}
    for _ in range(5):
        for binary in binaries:
            runs[binary].append(measure(binary, args, expected))
    for binary, results in runs.items():
        times, peaks = zip(*results)
        print(label, binary, f"{median(times):.1f} ms, {median(peaks):.1f} MiB", flush=True)


binaries = [Path(arg).resolve() for arg in sys.argv[1:]]
if not binaries:
    raise SystemExit("usage: python3 scripts/bench_session.py target/release/rscue [other-binary ...]")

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
            compare(f"roots-{i+1}", ["export", "./tree/..."])
            compare(f"select-{i+1}", ["export", "-e", "x", "./tree/..."])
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
    compare(f"chain-{width}", ["export", "wide.cue", "order.cue"])
    Path("order.cue").write_text("package w\n" + "".join(f"{x}: int\n" for x in reversed(labels)))
    compare(f"cycle-{width}", ["export", "wide.cue", "order.cue"])

    # All conditions depend on the same set of sibling comprehensions.
    # Put the writers first so the benchmark also runs on older evaluators.
    count = 1024
    Path("shared.cue").write_text(
        "gate: *false | bool\n"
        + "if true {gate: true}\n" * count
        + "".join(f"if gate {{out{i}: 1}}\n" for i in range(count))
    )
    compare(f"shared-condition-{count}", ["export", "shared.cue"])
