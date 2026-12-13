"""Compare Linux CLI binaries on very wide schemas and shared conditions."""
import argparse
import json
import os
from pathlib import Path
from statistics import median
from subprocess import run
from tempfile import TemporaryDirectory
from time import perf_counter


def sample(exe, argv):
    actions = [(os.POSIX_SPAWN_OPEN, fd, os.devnull, os.O_WRONLY, 0o600) for fd in (1, 2)]
    start = perf_counter()
    pid = os.posix_spawn(exe, [exe, *argv], os.environ, file_actions=actions)
    _, status, usage = os.wait4(pid, 0)
    elapsed = (perf_counter() - start) * 1000
    if os.waitstatus_to_exitcode(status) != 0:
        raise RuntimeError(f"Unexpected exit in {exe} {argv}")
    return elapsed, 1000 * (usage.ru_utime + usage.ru_stime), usage.ru_maxrss / 1024


def compare(name, argv, expected, *, ordered=True):
    if args.case and name not in args.case:
        return
    results = {}
    for exe in binaries:
        output = run([exe, *argv], capture_output=True, timeout=90)
        actual = json.loads(output.stdout) if output.returncode == 0 else None
        if actual != expected or (ordered and list(actual) != list(expected)):
            if exe == binaries[-1]:
                raise RuntimeError(f"Incorrect output from candidate for {name}: {output.stderr[:140]}")
            print(f"{name} {exe.name} excluded, status {output.returncode}", flush=True)
            continue
        results[exe] = []
    for i in range(args.runs):
        start = i % len(binaries)
        for exe in binaries[start:] + binaries[:start]:
            if exe in results:
                results[exe].append(sample(exe, argv))
    for exe, rows in results.items():
        stats = " ".join(f"{median(values):.2f}" for values in zip(*rows))
        print(f"{name} {exe.name} {stats}", flush=True)


widths = (2000, 10000, 20000, 40000)
conditions = (128, 512, 1024, 2048, 4096)
cases = [f"{order}-{width}" for width in widths for order in ("one", "same", "reverse")]
cases.extend(f"shared-{n}" for n in conditions)
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binaries", type=Path, nargs="+", help="put the candidate last")
parser.add_argument("--runs", type=int, default=5)
parser.add_argument("--case", action="append", choices=cases, help="repeat to select more workloads")
args = parser.parse_args()
binaries = [p.resolve(strict=True) for p in args.binaries]
if len(set(binaries)) != len(binaries) or args.runs < 1:
    parser.error("choose distinct binaries and a positive run count")
os.environ.update(CUE_REGISTRY="none")
print("case binary elapsed_ms cpu_ms peak_mib")
with TemporaryDirectory() as folder:
    os.chdir(folder)
    for width in widths:
        labels = [f"x{i:05d}" for i in range(width)]
        Path("w.cue").write_text("package w\n" + "".join(f"{x}: 1\n" for x in labels))
        expected = dict.fromkeys(labels, 1)
        compare(f"one-{width}", ["export", "w.cue"], expected)
        for order, fields in [("same", labels), ("reverse", reversed(labels))]:
            Path("o.cue").write_text("package w\n" + "".join(f"{x}: int\n" for x in fields))
            compare(f"{order}-{width}", ["export", "w.cue", "o.cue"], expected)
    for n in conditions:
        Path("shared.cue").write_text(
            "gate: *false | bool\n" + "if true {gate: true}\n" * n
            + "".join(f"if gate {{out{i}: 1}}\n" for i in range(n))
        )
        compare(
            f"shared-{n}",
            ["export", "shared.cue"],
            {"gate": True, **{f"out{i}": 1 for i in range(n)}},
            ordered=False,
        )
