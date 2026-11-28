#!/usr/bin/env python3
"""The reference implementation's default conversion (mobiusklein/mzpeak_prototyping examples/convert
at 40c6552, no flags -- Filip's `official_default_z3` baseline) of the corpus units >= 20 MB that
bench.py converted both ways. One TSV row per unit; resumable; outputs deleted after measuring.
usage: ref_default.py <reference-convert> <scratch> <results.tsv> <out.tsv> --corpus <data-dir> [--max-raw-gb N]"""
import argparse, csv, os, subprocess, tempfile, time
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("converter", type=lambda p: Path(p).resolve())
parser.add_argument("scratch")
parser.add_argument("results")
parser.add_argument("output")
parser.add_argument("--corpus", type=Path, required=True)
parser.add_argument("--max-raw-gb", type=float, default=float("inf"))
args = parser.parse_args()
conv, scratch, res, out, ROOT = args.converter, args.scratch, args.results, args.output, args.corpus
maxraw = args.max_raw_gb * 1e9
os.makedirs(scratch, exist_ok=True)
done = {l.split("\t")[0] for l in open(out)} if os.path.exists(out) else set()
if not done:
    open(out, "w").write("target\tunit\traw_bytes\tref_rc\tref_s\tref_bytes\tnote\n")
rows = [r for r in csv.DictReader(open(res), delimiter="\t")
        if r["default_rc"] == "0" and r["lossy_rc"] == "0" and 20e6 <= int(r["raw_bytes"]) <= maxraw]
for r in sorted(rows, key=lambda r: int(r["raw_bytes"])):
    if r["target"] in done:
        continue
    unit = os.path.join(ROOT, os.path.dirname(r["target"]), r["unit"])
    with tempfile.TemporaryDirectory(dir=scratch) as tmp:
        o = Path(tmp) / "ref.mzpeak"
        t0 = time.monotonic()
        try:
            p = subprocess.run([conv, unit, "-o", o], capture_output=True, text=True, timeout=3600)
            rc, note = p.returncode, " ".join((p.stderr or "").strip().splitlines()[-1:])[:200]
        except subprocess.TimeoutExpired:
            rc, note = "timeout", "3600 s"
        dt = round(time.monotonic() - t0, 1)
        size = o.stat().st_size if rc == 0 and o.is_file() else 0
    with open(out, "a") as f:
        f.write("\t".join(map(str, [r["target"], r["unit"], r["raw_bytes"], rc, dt, size, note.replace("\t", " ")])) + "\n")
    print(r["target"], rc, size, dt, flush=True)
print("REF DONE", flush=True)
