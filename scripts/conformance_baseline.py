"""Build the Milestone A package inventory with the reference CUE CLI.

The fixture checkout paths are local to the machine that runs the tests.
Tartan and schema-compat testdata have their own runners and are excluded here.
"""
import argparse
from collections import defaultdict
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from time import perf_counter


def packages(root):
    names = defaultdict(set)
    for source in sorted(root.rglob("*.cue")):
        if {"testdata", "cue.mod"}.intersection(source.relative_to(root).parts):
            continue
        # Include directories containing only hidden files. These test
        # whether both loaders correctly reject a build with no inputs.
        match = re.search(r"^package\s+(\w+)", source.read_text(encoding="utf-8-sig"), re.M)
        if match:
            names[source.parent].add(match[1])
    for directory, labels in sorted(names.items()):
        module = directory
        while module != root and not (module / "cue.mod/module.cue").is_file():
            module = module.parent
        path = "." if directory == module else f"./{directory.relative_to(module).as_posix()}/"
        for label in sorted(labels):
            yield module, path if len(labels) == 1 else f"{path.rstrip('/')}:{label}", label


def run(cue, module, target, *args):
    start = perf_counter()
    result = subprocess.run([cue, *args, target], cwd=module, capture_output=True, timeout=60)
    if result.returncode not in (0, 1):
        result.check_returncode()
    message = result.stderr.decode(errors="replace").strip()
    return dict(ok=result.returncode == 0, exit_code=result.returncode,
                elapsed_ms=(perf_counter() - start) * 1000, stdout_bytes=len(result.stdout),
                error_summary=message[:512] or None)


def inventory(cue, root):
    if not (root / "cue.mod/module.cue").is_file():
        raise SystemExit(f"Missing fixture module at {root}")
    cases = []
    for module, target, label in packages(root):
        cases.append(dict(target=target, packages=[label], module_root=str(module.relative_to(root)),
                          export=run(cue, module, target, "export", "--out", "json"),
                          eval=run(cue, module, target, "eval"), vet=run(cue, module, target, "vet"),
                          failure_category=None))
    successes = sum(case["export"]["ok"] for case in cases)
    print(f"{root.name} exported {successes}/{len(cases)} targets", flush=True)
    return dict(repo=root.name, path=str(root), packages=cases)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cue", default=os.getenv("CUE_BIN") or os.getenv("GO_CUE_BIN") or "cue")
    parser.add_argument("--fixtures", default=os.getenv("CUE_FIXTURES_DIR"), type=Path)
    parser.add_argument("--force", action="store_true", help="Replace an existing baseline.json")
    args = parser.parse_args()
    if not args.fixtures:
        parser.error("Set CUE_FIXTURES_DIR or pass --fixtures")
    output = args.fixtures.resolve() / "baseline.json"
    if not args.force and output.exists():
        parser.error(f"{output} exists. Use --force to replace it.")
    cue = shutil.which(args.cue)
    if not cue:
        parser.error(f"Reference CUE CLI not found at {args.cue}")
    cue = Path(cue).resolve()
    version = subprocess.check_output([cue, "version"], text=True).splitlines()[0]
    start = perf_counter()
    repos = {name: inventory(cue, output.parent / name)
             for name in ("cuenv", "rawkode-academy", "intar-dev")}
    cache = os.getenv("CUE_CACHE_DIR")
    cached = (sorted(p.name for p in (Path(cache) / "mod/extract/github.com/cuenv").glob("cuenv@*"))
              if cache else [])
    report = dict(cue_version=version, generated_at=datetime.now(timezone.utc).isoformat(),
                  total_wall_seconds=perf_counter() - start, repos=repos, cached_cuenv_modules=cached)
    with output.open("w" if args.force else "x", encoding="utf-8") as file:
        json.dump(report, file, indent=2)
        file.write("\n")


if __name__ == "__main__":
    main()
