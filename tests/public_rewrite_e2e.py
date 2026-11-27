#!/usr/bin/env python3
"""Rewrite a published archive corpus through the CLI and verify Draft 6 and entity identities."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from functools import partial
import hashlib
import json
from pathlib import Path
import subprocess
import sys

from pxd_e2e import metadata


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def check(source, *, args, binary_hash):
    relative = source.relative_to(args.corpus)
    output = args.output / relative
    output.parent.mkdir(parents=True, exist_ok=True)
    receipt = args.receipts / relative.with_suffix("")
    receipt.mkdir(parents=True, exist_ok=True)
    result = {"input": str(relative), "input_sha256": sha256(source), "binary_sha256": binary_hash}
    cmd = [args.binary, source, "-o", output, "--to", "mzpeak", "--force"]
    with (receipt / "convert.log").open("w") as log:
        result["convert_exit"] = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT).returncode
    if result["convert_exit"] == 0:
        result["output_sha256"] = sha256(output)
        cmd = [sys.executable, args.gate, "--spec", args.spec, *(["--deep-signal"] if args.deep_signal else []),
               *[arg for obo in args.obo for arg in ("--obo", obo)],
               "--json", receipt / "gate.json", output]
        with (receipt / "gate.log").open("w") as log:
            result["gate_exit"] = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT).returncode
        try:
            before, after = metadata(source), metadata(output)
            # Some old writers emitted an empty chromatogram placeholder with no native ID.
            placeholder = ("chromatogram", "")
            result["empty_chromatogram_row"] = {"before": placeholder in before, "after": placeholder in after}
            before.pop(placeholder, None)
            after.pop(placeholder, None)
            result["entities_checked"] = len(before)
            result["same_entity_ids_and_ms_levels"] = before == after
            if before != after:
                result["changed_examples"] = sorted(key for key in before.keys() | after.keys()
                                                    if key not in before or key not in after or
                                                    before[key] != after[key])[:5]
        except Exception as error:
            result["entity_check_error"] = repr(error)
    result["passed"] = result.get("gate_exit") == 0 and result.get("same_entity_ids_and_ms_levels") is True
    (receipt / "receipt.json").write_text(json.dumps(result, indent=2) + "\n")
    print(relative, "PASS" if result["passed"] else "FAIL", flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("binary", "gate", "spec", "corpus", "output", "receipts"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--obo", type=Path, action="append", default=[])
    parser.add_argument("--deep-signal", action="store_true", help="decode all chunk values in each rewritten archive")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.corpus.resolve() == args.output.resolve() or args.output.resolve().is_relative_to(args.corpus.resolve()):
        parser.error("--output must be outside the source corpus")
    sources = sorted(args.corpus.rglob("*.mzpeak"), key=lambda p: -p.stat().st_size)
    if not sources:
        parser.error("source corpus contains no archives")
    case = partial(check, args=args, binary_hash=sha256(args.binary))
    with ThreadPoolExecutor(args.jobs) as workers:
        results = list(workers.map(case, sources))
    (args.receipts / "aggregate.json").write_text(json.dumps(results, indent=2) + "\n")
    return int(any(not result["passed"] for result in results))


if __name__ == "__main__":
    sys.exit(main())
