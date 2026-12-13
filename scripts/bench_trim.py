"""Compare trim on redundant defaults. Validate every result before reporting."""
import json
from pathlib import Path
from statistics import median
from subprocess import PIPE, run
import sys
from tempfile import TemporaryDirectory
from time import perf_counter

from bench_projects import equal

binaries = [Path(arg).resolve() for arg in sys.argv[1:]]
if not binaries:
    raise SystemExit("usage: python3 scripts/bench_trim.py target/release/rscue [other-binary ...]")

with TemporaryDirectory() as work:
    for size in (16, 64, 128):
        schema = "data: [string]: {enabled: *true | bool, port: *8080 | int}\n"
        source = schema + "".join(
            f"data: s{i}: {{enabled:true, port:8080}}\n" for i in range(size)
        )
        expected = {"data": {f"s{i}": {"enabled": True, "port": 8080} for i in range(size)}}
        samples = {binary: [] for binary in binaries}
        for i in range(5):
            offset = i % len(binaries)
            for binary in binaries[offset:] + binaries[:offset]:
                start = perf_counter()
                result = run([binary, "trim", "-"], cwd=work, input=source, text=True,
                             stdout=PIPE, check=True).stdout
                samples[binary].append((perf_counter() - start) * 1000)
                if result.count("enabled:") != 1 or result.count("port:") != 1:
                    raise RuntimeError(f"{binary} failed to remove redundant fields")
                data = run([binary, "export", "-"], cwd=work, input=result, text=True,
                           stdout=PIPE, check=True).stdout
                if not equal(json.loads(data), expected):
                    raise RuntimeError(f"{binary} changed the exported data")
        for binary, durations in samples.items():
            print(f"trim-{size}", binary, f"{median(durations):.2f} ms", flush=True)
