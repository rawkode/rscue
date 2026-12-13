"""Compare CLI exports on the Milestone A checkouts using a warm CUE cache.

Put the reference binary first. A mismatch omits that sample set and causes
a nonzero exit after the other targets have been measured.
"""
import argparse
from decimal import Decimal
import json
import os
from pathlib import Path
from statistics import median
import sys
from subprocess import TimeoutExpired, run
from time import perf_counter


PROJECTS = (
    ("cuenv", "./schema"),
    ("cuenv", "./examples/ci-aws-secrets"),
    ("intar-dev", "."),
    ("intar-dev", "./ci"),
    ("rawkode-academy", ".:cuenv"),
    ("rawkode-academy", "./projects/rawkode.academy/website"),
    ("rawkode-academy", "./projects/rawkode.academy/platform/courses"),
    ("rawkode-academy", "./projects/tartan"),
    ("rawkode-academy", "./projects/rawkode.academy/..."),
)


def reject_constant(value):
    raise ValueError(f"invalid JSON number {value}")


def unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate key in JSON export")
    return fields


def documents(output):
    """Preserve root order in wildcard exports, disregarding object key order."""
    decoder = json.JSONDecoder(
        parse_float=Decimal, parse_int=Decimal,
        parse_constant=reject_constant, object_pairs_hook=unique_fields,
    )
    result = []
    position = 0
    while position < len(output):
        if output[position].isspace():
            position += 1
            continue
        value, position = decoder.raw_decode(output, position)
        result.append(value)
    if not result:
        raise ValueError("empty export")
    return result


def equal(a, b):
    # Python treats True and 1 as equal. JSON distinguishes them.
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(equal(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(equal(a[k], b[k]) for k in a)
    return a == b


def benchmark(root, repo, package, binaries, runs):
    samples = {binary: [] for binary in binaries}
    expected = None
    rejected = set()
    for i in range(runs):
        start_index = i % len(binaries)
        for binary in binaries[start_index:] + binaries[:start_index]:
            if binary in rejected:
                continue
            start = perf_counter()
            try:
                result = run([binary, "export", "--out", "json", package], cwd=root / repo,
                             capture_output=True, timeout=90)
                elapsed = (perf_counter() - start) * 1000
                if result.returncode:
                    reason = result.stderr.decode(errors="replace").strip()
                    raise ValueError(reason or f"exit status {result.returncode}")
                actual = documents(result.stdout.decode())
            except (TimeoutExpired, ValueError) as error:
                print(f"{binary} failed on {repo} {package}\n{error}", file=sys.stderr)
                if binary == binaries[0]:
                    return False
                rejected.add(binary)
                continue
            if expected is None:
                expected = actual
            elif not equal(expected, actual):
                print(f"output mismatch on {repo} {package} with {binary}", file=sys.stderr)
                rejected.add(binary)
                continue
            samples[binary].append(elapsed)
    for binary, times in samples.items():
        if binary not in rejected:
            print(repo, package, f"roots={len(expected)}", binary, f"{median(times):.2f} ms", flush=True)
    return not rejected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--fixtures", type=Path, default=os.getenv("CUE_FIXTURES_DIR"))
    parser.add_argument("--runs", type=int, default=5)
    args = parser.parse_args()
    if args.fixtures is None or args.runs < 1:
        parser.error("provide --fixtures or CUE_FIXTURES_DIR and a positive run count")
    binaries = [path.resolve() for path in args.binaries]
    if len(set(binaries)) != len(binaries):
        parser.error("each binary must be distinct")
    os.environ["CUE_REGISTRY"] = "none"
    valid = True
    for repo, package in PROJECTS:
        valid &= benchmark(args.fixtures, repo, package, binaries, args.runs)
    if not valid:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
