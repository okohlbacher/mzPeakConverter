#!/usr/bin/env python3
"""The reference implementation's default conversion (mobiusklein/mzpeak_prototyping examples/convert
at 40c6552, no flags -- Filip's `official_default_z3` baseline) of the corpus units >= 20 MB that
bench.py converted both ways. One TSV row per unit; resumable; outputs deleted after measuring.
usage: ref_default.py <reference-convert> <scratch> <results.tsv> <out.tsv> [--max-raw-gb N]"""
import csv, os, subprocess, sys, time
conv, scratch, res, out = sys.argv[1:5]
maxraw = float(sys.argv[sys.argv.index("--max-raw-gb") + 1]) * 1e9 if "--max-raw-gb" in sys.argv else 1e18
ROOT = os.path.expanduser("~/Claude/mzpeak-example-data/data")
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
    o = os.path.join(scratch, "ref.mzpeak")
    t0 = time.time()
    try:
        p = subprocess.run([conv, unit, "-o", o], capture_output=True, text=True, timeout=3600)
        rc, note = p.returncode, " ".join((p.stderr or "").strip().splitlines()[-1:])[:200]
    except subprocess.TimeoutExpired:
        rc, note = "timeout", "3600 s"
    dt = round(time.time() - t0, 1)
    size = os.path.getsize(o) if rc == 0 and os.path.exists(o) else 0
    if os.path.exists(o):
        os.remove(o)
    with open(out, "a") as f:
        f.write("\t".join(map(str, [r["target"], r["unit"], r["raw_bytes"], rc, dt, size, note.replace("\t", " ")])) + "\n")
    print(r["target"], rc, size, dt, flush=True)
print("REF DONE", flush=True)
