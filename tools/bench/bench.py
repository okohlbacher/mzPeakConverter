#!/usr/bin/env python3
"""Corpus benchmark: every archive the example-data corpus publishes (the units, recipes and source
fallbacks of mzPeakConverter's tools/corpus_reconvert.py), converted twice with ONE mzpeak-convert
build -- the default, and `--mz-ppm 0.01 --intensity-rel-error 0.001` -- into a scratch directory; the corpus's
own archives are not touched. Supply the path to the corpus data directory. One TSV row per archive; resumable. Archives are deleted after they
are measured (the host disk is small).

usage: bench.py <converter> <scratch-dir> <out.tsv> --corpus <data-dir> [--jobs N]
"""
import argparse, os, sys, json, shlex, subprocess, tempfile, time, zipfile, concurrent.futures as cf
from pathlib import Path
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tools/
import corpus_reconvert as R

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("converter", type=lambda p: Path(p).resolve())
parser.add_argument("scratch", type=Path)
parser.add_argument("tsv", type=Path)
parser.add_argument("--corpus", type=lambda p: Path(p).resolve(), required=True)
parser.add_argument("--jobs", type=int, default=1)
parser.add_argument("--candidate", default="--mz-ppm 0.01 --intensity-rel-error 0.001",
                    help="shell-quoted candidate options; use a new TSV for each option set")
args = parser.parse_args()
conv, scratch, tsv, jobs, ROOT = args.converter, args.scratch, args.tsv, args.jobs, args.corpus
LOSSY = shlex.split(args.candidate)
help_text = subprocess.run([conv, "--help"], capture_output=True, text=True, check=True).stdout
missing = [flag for flag in LOSSY if flag.startswith("--") and flag not in help_text]
if missing:
    parser.error(f"converter lacks {', '.join(missing)}; supply the historical build or --candidate")
if not ROOT.is_dir():
    parser.error(f"corpus is not a directory: {ROOT}")
COLS = ["target", "unit", "flags", "raw_bytes", "default_rc", "default_s", "default_bytes",
        "lossy_rc", "lossy_s", "lossy_bytes", "lossy_transformations", "note"]

def raw_bytes(p: Path) -> int:
    if p.is_dir():
        return sum(f.stat().st_size for f in p.rglob("*") if f.is_file())
    n = p.stat().st_size
    ibd = p.with_suffix(".ibd")
    return n + (ibd.stat().st_size if p.suffix.lower() == ".imzml" and ibd.exists() else 0)

def run(unit, out, flags):
    t0 = time.monotonic()
    r = subprocess.run([conv, str(unit), "-o", str(out), "--force", "-q", *flags], capture_output=True, text=True)
    dt = round(time.monotonic() - t0, 1)
    size = out.stat().st_size if r.returncode == 0 and out.exists() else 0
    meta = {}
    if size:
        try:
            meta = json.loads(zipfile.ZipFile(out).read("mzpeak_index.json"))["metadata"]
        except Exception:
            pass
    out.unlink(missing_ok=True)
    return r.returncode, dt, size, meta, " ".join((r.stderr or "").strip().splitlines()[-1:])

def one(job):
    target, cands, recipes = job
    with tempfile.TemporaryDirectory(dir=scratch) as tmp:
        return measure(target, cands, recipes, Path(tmp))

def measure(target, cands, recipes, tmp):
    for unit, sample in cands:                      # the corpus's own fallback order
        flags = [*R.recipe_for(unit, recipes).flags, *R.sample_flags(sample)]
        rc0, s0, b0, _, e0 = run(unit, tmp / "default.mzpeak", flags)
        if rc0 != 3:
            break
    note = [] if rc0 == 0 else [e0]
    if rc0 != 0:
        rc1, s1, b1, m1 = "skipped", "", "", {}
    elif "--lossless" in flags or (
        "--mz-ppm" in LOSSY and "--layout" in flags and flags[flags.index("--layout") + 1] == "point"
    ):
        rc1, s1, b1, m1 = "n/a", "", "", {}
        note.append("candidate conflicts with the recipe's signal options")
    else:
        rc1, s1, b1, m1, e1 = run(unit, tmp / "candidate.mzpeak", flags + LOSSY)
        if rc1 != 0:
            note.append(e1)
    tr = [t for t in (m1.get("transformations") or []) if t.startswith(("grid-fit:", "intensity-rel:"))]
    return [str(target.relative_to(ROOT)), unit.name, " ".join(flags), raw_bytes(unit), rc0, s0, b0,
            rc1, s1, b1, ",".join(tr), " | ".join(note).replace("\t", " ")[:300]]

def main():
    scratch.mkdir(parents=True, exist_ok=True)
    units = R.find_units(ROOT)
    recipes, pinned, skipped, governed = R.load_recipes(ROOT)
    if governed:
        units = R.apply_recipes(units, pinned, skipped, governed)
    groups = R.group_by_target(units, recipes)
    done = set()
    if os.path.exists(tsv):
        done = {ln.split("\t")[0] for ln in open(tsv)}
    else:
        open(tsv, "w").write("\t".join(COLS) + "\n")
    todo = sorted((t for t in groups if str(t.relative_to(ROOT)) not in done),
                  key=lambda t: raw_bytes(groups[t][0][0]))
    print(f"{len(groups)} archives, {len(todo)} to run", flush=True)
    with cf.ThreadPoolExecutor(jobs) as ex:
        for row in ex.map(one, [(t, groups[t], recipes) for t in todo]):
            with open(tsv, "a") as fh:
                fh.write("\t".join(str(x) for x in row) + "\n")
            print(row[0], row[4], row[6], row[7], row[9], flush=True)
    print("BENCH DONE", flush=True)

main()
