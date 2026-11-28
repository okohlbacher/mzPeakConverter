"""Run staged PXD files through the CLI and independent Draft 6 checks.

The TSV contains id, format (mzml/thermo/tdf), original path, bytes, mode
(default/point/lossless) and roundtrip (0/1). Stage each input as the sole
file or vendor directory under WORK/inputs/ID, or pass --stage. Paths in the mirror are read-only.
Results identify the input, executable, exact commands and checked measurements.
"""
import argparse
import base64
import csv
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import traceback
import xml.etree.ElementTree as ET
import zipfile
import zlib
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pyarrow.parquet as pq

MZML = "{http://psi.hupo.org/ms/mzml}"
TYPE = {"MS:1000521": "<f4", "MS:1000523": "<f8",
        "MS:1000519": "<i4", "MS:1000522": "<i8"}


def digest(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def mzml_rows(path, signals):
    """Hash the decoded full primary arrays by numeric value across storage widths."""
    rows = {}
    for _, el in ET.iterparse(path):
        if el.tag not in {MZML + "spectrum", MZML + "chromatogram"}:
            continue
        key = (el.tag.split("}")[-1], el.attrib["id"])
        if key in rows:
            raise ValueError(f"duplicate mzML entity {key}")
        arrays = {}
        if signals:
            for array in el.iter(MZML + "binaryDataArray"):
                terms = {node.get("accession") for node in array.iter(MZML + "cvParam")}
                primary = terms & {"MS:1000514", "MS:1000515", "MS:1000595"}
                if not primary:
                    continue
                dtype, = terms & TYPE.keys()
                payload = base64.b64decode(array.findtext(MZML + "binary") or "")
                if "MS:1000574" in terms and payload:
                    payload = zlib.decompress(payload)
                values = np.frombuffer(payload, dtype=TYPE[dtype])
                if np.issubdtype(values.dtype, np.integer) and values.size and (
                    int(values.min()) < -(2**53) or int(values.max()) > 2**53
                ):
                    raise ValueError("large integer primary array needs exact integer comparison")
                array_id, = primary
                if array_id in arrays:
                    raise ValueError(f"two primary arrays {array_id} in {key}")
                values = values.astype("<f8", copy=False)
                unit = next(c.get("unitAccession") for c in array.iter(MZML + "cvParam")
                            if c.get("accession") == array_id)
                # Draft 6 stores chromatogram time in minutes. Compare the same
                # physical coordinate before hashing IEEE values. No ppm tolerance.
                if array_id == "MS:1000595":
                    divisors = {"UO:0000010": 60, "UO:0000028": 60000, "UO:0000031": 1}
                    if unit not in divisors:
                        raise ValueError(f"unrecognized chromatogram time unit {unit} in {key}")
                    values = values / divisors[unit]
                    unit = "UO:0000031"
                fingerprint = hashlib.sha256(values.tobytes()).hexdigest()
                arrays[array_id] = (len(values), unit, fingerprint)
        rows[key] = (int(el.attrib["defaultArrayLength"]), arrays)
        el.clear()
    return rows


def metadata(path):
    records = {}
    with zipfile.ZipFile(path) as archive:
        index = json.loads(archive.read("mzpeak_index.json"))
        for entry in index["files"]:
            kind = entry["entity_type"]
            if entry["data_kind"] != "metadata" or kind not in {"spectrum", "chromatogram", "wavelength_spectrum"}:
                continue
            with archive.open(entry["name"]) as member:
                pf = pq.ParquetFile(member)
                columns = ["id", "ms_level"] if kind == "spectrum" else ["id"]
                for batch in pf.iter_batches(columns=columns):
                    for row in batch.to_pylist():
                        key = (kind, row["id"])
                        if key in records:
                            raise ValueError(f"duplicate entity {key}")
                        records[key] = row.get("ms_level")
    return records


def tdf_members(archive):
    names = {"analysis.tdf", "analysis.tdf_bin"}
    members = [info for info in archive.infolist()
               if Path(info.filename).name.lower() in names
               and "__MACOSX" not in Path(info.filename).parts]
    if len(members) != 2 or {Path(i.filename).name.lower() for i in members} != names:
        raise ValueError(f"expected one native TDF pair in {archive.filename}")
    if len({Path(i.filename).parent for i in members}) != 1:
        raise ValueError(f"TDF members occupy different directories in {archive.filename}")
    return {Path(info.filename).name.lower(): info for info in members}


def staged_identity(source, staged, row):
    if source.stat().st_size != int(row["bytes"]):
        raise ValueError(f"mirror size changed for {source}")
    input_sha = digest(source)
    if row["format"] != "tdf":
        staged_sha = digest(staged)
        if staged_sha != input_sha:
            raise ValueError(f"staged file SHA-256 differs from mirror: {staged}")
        return input_sha, {staged.name: staged_sha}
    with zipfile.ZipFile(source) as archive:
        members = tdf_members(archive)
        if {file.name for file in staged.iterdir()} != members.keys():
            raise ValueError(f"staged directory does not contain exactly the native TDF pair: {staged}")
        verified = {}
        for name, info in members.items():
            with archive.open(info) as member:
                expected = hashlib.file_digest(member, "sha256").hexdigest()
            actual = digest(staged / name)
            if actual != expected:
                raise ValueError(f"staged file SHA-256 differs from mirror ZIP member: {staged / name}")
            verified[name] = actual
    return input_sha, verified


def stage(work, row):
    source = Path(row["path"])
    if source.stat().st_size != int(row["bytes"]):
        raise ValueError(f"mirror size changed for {source}")
    target = work / "inputs" / row["id"]
    target.mkdir(parents=True, exist_ok=True)
    if row["format"] != "tdf":
        shutil.copyfile(source, target / source.name)
        return
    directory = target / "staged.d"
    directory.mkdir(exist_ok=True)
    with zipfile.ZipFile(source) as archive:
        for name, info in tdf_members(archive).items():
            with archive.open(info) as src, (directory / name).open("wb") as dst:
                shutil.copyfileobj(src, dst, 4 << 20)


def run_case(ctx, row):
    out = ctx.work / "outputs" / row["id"]
    out.mkdir(parents=True, exist_ok=True)
    result = {"id": row["id"], "input": row, "binary_sha256": ctx.binary_sha, "commands": []}

    def run(name, *args):
        cmd = list(map(str, args))
        result["commands"].append(cmd)
        with (out / (name + ".log")).open("w") as log:
            status = subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT)
        if status.returncode:
            raise RuntimeError(f"{name} exited {status.returncode}, see {out}/{name}.log")

    def gate(name, path):
        run(name, sys.executable, ctx.gate, "--spec", ctx.spec, *(["--deep-signal"] if ctx.deep_signal else []),
            *[arg for obo in ctx.obo for arg in ("--obo", obo)],
            "--json", out / (name + ".json"), path)

    try:
        if ctx.stage:
            stage(ctx.work, row)
        staged, = (ctx.work / "inputs" / row["id"]).iterdir()
        archive = out / "run.mzpeak"
        options = {"default": [], "point": ["--layout", "point"], "lossless": ["--lossless"]}[row["mode"]]
        result["input_sha256"], result["staged_sha256"] = staged_identity(
            Path(row["path"]), staged, row)
        if expected_error := row.get("source_error"):
            cmd = list(map(str, [ctx.binary, staged, "-o", archive, "--force", *options]))
            result["commands"].append(cmd)
            proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            (out / "convert.log").write_text(proc.stdout)
            if proc.returncode == 0 or expected_error not in proc.stdout or archive.exists():
                raise ValueError(f"damaged source was not rejected as expected: {proc.returncode}")
            result.update(passed=True, rejected_damaged_source=True)
            (out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
            print(row["id"], "PASS (damaged source rejected)", flush=True)
            return result
        run("convert", ctx.binary, staged, "-o", archive, "--force", *options)
        gate("draft6", archive)
        records = metadata(archive)
        result["entities"] = {kind: sum(1 for k, _ in records if k == kind) for kind in {k for k, _ in records}}
        if not records:
            raise ValueError("empty archive from a mirror acquisition")
        check_values = row["mode"] == "lossless"
        source = mzml_rows(staged, check_values) if row["format"] == "mzml" else None
        if source is not None:
            for kind, identifier in source:
                if (kind, identifier) not in records and ("wavelength_spectrum", identifier) not in records:
                    raise ValueError(f"source {kind} {identifier} is missing from archive")
            n = sum(k in {"spectrum", "wavelength_spectrum"} for k, _ in records)
            if n != sum(k == "spectrum" for k, _ in source):
                raise ValueError(f"source/archive spectrum count mismatch ({n})")
        if row["roundtrip"] == "1":
            xml = out / "roundtrip.mzML"
            run("export", ctx.binary, archive, "-o", xml, "--force")
            exported = mzml_rows(xml, check_values)
            expected = {("spectrum" if k == "wavelength_spectrum" else k, i) for k, i in records}
            if expected != set(exported):
                raise ValueError(f"exported identities differ ({len(expected)} vs {len(exported)})")
            if check_values:
                for key, value in source.items():
                    if exported[key] != value:
                        raise ValueError(f"source/exported point count or primary signal differs for {key}")
                result["exact_entities_checked"] = len(source)
            roundtrip = out / "reimport.mzpeak"
            run("reimport", ctx.binary, xml, "-o", roundtrip, "--force", *options)
            gate("reimport-draft6", roundtrip)
            if records != metadata(roundtrip):
                raise ValueError("entity IDs or MS levels changed during reimport")
            shifted = out / "ms2.mzpeak"
            run("filter", ctx.binary, archive, "--ms-level", "2", "-o", shifted, "--force")
            gate("filter-draft6", shifted)
            expected = {i for (k, i), level in records.items() if k == "spectrum" and level == 2}
            actual = {i for (k, i), level in metadata(shifted).items() if k == "spectrum"}
            if expected != actual:
                raise ValueError("MS2 filter changed the selected spectrum IDs")
            result["filtered_spectra_checked"] = len(expected)
        result.update(passed=True, archive_sha256=digest(archive))
    except Exception:
        result.update(passed=False, error=traceback.format_exc())
    (out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(row["id"], "PASS" if result["passed"] else result["error"].splitlines()[-1], flush=True)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("work", "manifest", "binary", "gate", "spec"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--obo", type=Path, action="append", default=[], help="local ontology for the Draft 6 gate")
    parser.add_argument("--deep-signal", action="store_true", help="decode and validate every chunk in all three outputs")
    parser.add_argument("--stage", action="store_true", help="copy the pinned mirror inputs to scratch")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--id", action="append")
    ctx = parser.parse_args()
    ctx.binary_sha = digest(ctx.binary)
    with ctx.manifest.open() as f:
        cases = list(csv.DictReader(f, delimiter="\t"))
    if ctx.id:
        cases = [row for row in cases if row["id"] in ctx.id]
    if not cases:
        raise SystemExit("no cases selected")
    with ThreadPoolExecutor(ctx.jobs) as executor:
        results = list(executor.map(lambda row: run_case(ctx, row), cases))
    sys.exit(any(not r["passed"] for r in results))
