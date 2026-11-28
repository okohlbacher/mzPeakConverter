"""Compare two independent mzPeak readers on a directory of public archives.

The mirror's OpenMS tools.json supplies the executable and runtime environment.
OpenMS exports are reusable when their input, executable, invocation and output digests match.
An archive's result contains strict comparisons and separate measurements for
empty-array representation and for nonzero primary signal. The latter two do
not change the strict measurement.
"""
import argparse
import base64
from concurrent.futures import ProcessPoolExecutor
from functools import partial
import gzip
import hashlib
import inspect
import json
import os
from pathlib import Path
import subprocess
import tempfile
import zlib

from lxml import etree
import numpy as np

NS = "{http://psi.hupo.org/ms/mzml}"
TYPES = {"MS:1000521": "<f4", "MS:1000523": "<f8", "MS:1000519": "<i4", "MS:1000522": "<i8"}
ASCII = "MS:1001479"
TELEMETRY = {"MS:1000820", "MS:1000821", "MS:1000822", "MS:1000786"}
PRIMARY = {"MS:1000514", "MS:1000515", "MS:1000595", "MS:1000617"}
UNSUPPORTED_WIRE_ENCODING = {
    "MS:1000572",  # Binary data compression type, without a concrete codec
    "MS:1002312", "MS:1002313", "MS:1002314",  # Numpress
    "MS:1002746", "MS:1002747", "MS:1002748",  # Numpress with zlib
    "MS:1003088", "MS:1003089", "MS:1003090",  # Truncation/prediction with zlib
    "MS:1003780", "MS:1003781", "MS:1003782",  # Zstandard
    "MS:1003783", "MS:1003784", "MS:1003785",  # Numpress with Zstandard
    "MS:1003826",  # Coordinate grid
    "MS:1002840", "MS:1002841", "MS:1002842", "MS:1002843",  # External mzMLb data
    "IMS:1000101", "IMS:1000102", "IMS:1000103", "IMS:1000104",  # External imzML data
}


def signature(values):
    return (len(values), hashlib.blake2b(values, digest_size=16).hexdigest())


def validate_primary(key, declared, sizes):
    if declared < 0:
        raise ValueError(f"invalid defaultArrayLength in {key}: {declared}")
    coordinate = {"MS:1000595"} if key[0] == "chromatogram" else {"MS:1000514", "MS:1000617"}
    signal = "MS:1000515" in sizes or (
        key[0] == "chromatogram" and any(term.startswith("telemetry:") for term in sizes))
    if declared and (not signal or not coordinate.intersection(sizes)):
        raise ValueError(f"missing or unsupported primary coordinate/signal pair in {key}")
    for term, size in sizes.items():
        if size != declared:
            raise ValueError(f"primary array {term} in {key} has {size} values; defaultArrayLength is {declared}")


def entities(path):
    result = {}
    groups = {}
    tags = tuple(NS + name for name in ("referenceableParamGroup", "spectrum", "chromatogram"))
    with path.open("rb") as stream:
        for _, node in etree.iterparse(stream, tag=tags, huge_tree=True):
            if node.tag == NS + "referenceableParamGroup":
                name = node.get("id")
                if name in groups:
                    raise ValueError(f"duplicate referenceableParamGroup {name!r}")
                groups[name] = {c.get("accession"): (c.get("unitAccession"), c.get("value")) for c in node.iter(NS + "cvParam")}
                node.clear()
                continue
            key = (node.tag.split("}")[-1], node.get("id"))
            if key in result:
                raise ValueError(f"duplicate entity {key}")
            declared = int(node.get("defaultArrayLength"))
            arrays = {}
            for array in node.iter(NS + "binaryDataArray"):
                terms = {}
                for ref in array.findall(NS + "referenceableParamGroupRef"):
                    name = ref.get("ref")
                    if name not in groups:
                        raise ValueError(f"unknown referenceableParamGroup {name!r} in {key}")
                    terms.update(groups[name])
                terms.update({c.get("accession"): (c.get("unitAccession"), c.get("value")) for c in array.iter(NS + "cvParam")})
                known = PRIMARY & terms.keys()
                if key[0] == "chromatogram":
                    known |= TELEMETRY & terms.keys()
                    if not terms.get("MS:1000786", (None, None))[1]:
                        known.discard("MS:1000786")
                if not known:
                    continue
                dtypes = (TYPES.keys() | {ASCII}) & terms.keys()
                if len(known) != 1 or len(dtypes) != 1:
                    raise ValueError(f"unsupported or ambiguous primary array descriptor in {key}: {sorted(terms)}")
                kind, = known
                dtype, = dtypes
                unit, name = terms[kind]
                length = int(array.get("arrayLength", declared))
                telemetry = kind in TELEMETRY
                if UNSUPPORTED_WIRE_ENCODING.intersection(terms) or {"MS:1000574", "MS:1000576"} <= terms.keys():
                    raise ValueError(f"unsupported or ambiguous binary compression/storage in {key}: {sorted(terms)}")
                raw = base64.b64decode(array.findtext(NS + "binary") or "")
                if "MS:1000574" in terms and raw:
                    raw = zlib.decompress(raw)
                if dtype == ASCII:
                    if not telemetry or (raw and not raw.endswith(b"\0")) or not raw.isascii():
                        raise ValueError(f"unsupported or malformed ASCII array in {key}: {kind}")
                    x = np.asarray(raw.split(b"\0")[:-1], dtype=object)
                else:
                    x = np.frombuffer(raw, dtype=TYPES[dtype])
                    x = x.astype("<i8" if telemetry and x.dtype.kind == "i" else "<f8", copy=False)
                if telemetry:
                    if len(x) != length:
                        raise ValueError(f"telemetry array {kind} in {key} has {len(x)} values; expected {length}")
                    if length != declared:
                        # mzML permits explicitly sized auxiliary arrays.
                        continue
                    kind = "telemetry:" + json.dumps([kind, name if kind == "MS:1000786" else None, unit],
                                                      separators=(",", ":"))
                if kind == "MS:1000595":
                    divisor = {"UO:0000010": 60, "UO:0000028": 60000, "UO:0000031": 1, None: 1}.get(unit)
                    if divisor is None:
                        raise ValueError(f"unsupported primary time unit {unit} in {key}")
                    x = x / divisor
                # MS peak intensities exposed by OpenMS use single precision.
                if kind == "MS:1000515":
                    x = x.astype("<f4")
                if kind in arrays:
                    raise ValueError(f"duplicate primary array in {key}: {kind}")
                arrays[kind] = x
            validate_primary(key, declared, {term: len(x) for term, x in arrays.items()})
            intensity = arrays.get("MS:1000515")
            nonzero = intensity != 0 if intensity is not None else None
            fingerprints = {}
            for kind, x in arrays.items():
                if x.dtype.kind == "O":
                    # Null separators preserve both string boundaries and trailing empty values.
                    whole = (len(x), signature(b"ascii:" + b"".join(value + b"\0" for value in x))[1])
                    positive = whole
                else:
                    whole = signature(x)
                    positive = signature(x[nonzero]) if nonzero is not None and len(x) == len(nonzero) else whole
                fingerprints[kind] = (whole, positive)
            result[key] = declared, fingerprints
            node.clear()
            while node.getprevious() is not None:
                del node.getparent()[0]
    return result


def compare(a, b):
    for rows in (a, b):
        for key, (declared, arrays) in rows.items():
            validate_primary(key, declared, {term: values[0][0] for term, values in arrays.items()})
    shared = a.keys() & b.keys()
    result = dict(common=len(shared), independent=len(a), candidate=len(b),
                  only_independent=len(a.keys() - b.keys()), only_candidate=len(b.keys() - a.keys()),
                  example_only_independent=sorted(a.keys() - b.keys())[:3],
                  example_only_candidate=sorted(b.keys() - a.keys())[:3],
                  independent_points=sum(n for n, _ in a.values()), candidate_points=sum(n for n, _ in b.values()),
                  identical_primary=0, identical_allowing_absent_empty_arrays=0,
                  identical_nonzero_primary=0, differences={}, trace_differences=[])
    for key in sorted(shared):
        n, x = a[key]
        m, y = b[key]
        same = n == m and x.keys() == y.keys() and all(v[0] == y[k][0] for k, v in x.items())
        empty = n == m == 0 and all(v[0][0] == 0 for v in [*x.values(), *y.values()])
        result["identical_primary"] += same
        result["identical_allowing_absent_empty_arrays"] += same or empty
        result["identical_nonzero_primary"] += empty or (x.keys() == y.keys() and all(v[1] == y[k][1] for k, v in x.items()))
        if not (same or empty):
            changed = sorted(k for k in x.keys() | y.keys() if k not in x or k not in y or x[k][0] != y[k][0])
            changed_roles = sorted({k if k in PRIMARY else "telemetry" for k in changed})
            label = f"{key[0]} {' '.join(changed_roles)}"
            if key[0] == "chromatogram":
                result["trace_differences"].append({"id": key[1], "class": label,
                                                     "roles": changed})
            group = result["differences"].setdefault(label, {"count": 0, "examples": []})
            group["count"] += 1
            if len(group["examples"]) < 3:
                group["examples"].append([key[1], n, m])
    return result


def file_hash(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def extractor_sha256():
    """Identify the code and vocabulary used to fingerprint decoded measurements."""
    extractor = (inspect.getsource(entities) + inspect.getsource(validate_primary)
                 + inspect.getsource(signature) + repr(sorted(TYPES.items())) + repr(sorted(PRIMARY))
                 + repr(sorted(TELEMETRY)) + ASCII + repr(sorted(UNSUPPORTED_WIRE_ENCODING)))
    return hashlib.sha256(extractor.encode()).hexdigest()


def reference_entities(path, cache, export_sha=None):
    key = [extractor_sha256(), export_sha or file_hash(path)]
    if cache.exists():
        with gzip.open(cache, "rt") as source:
            saved = json.load(source)
        if saved["key"] == key:
            return {(kind, name): (n, {k: tuple(map(tuple, v)) for k, v in a.items()})
                    for kind, name, n, a in saved["rows"]}
    rows = entities(path)
    temp = cache.with_suffix(f".{os.getpid()}.tmp")
    with gzip.open(temp, "wt", compresslevel=1) as output:
        json.dump({"key": key, "rows": [[*entity, n, arrays] for entity, (n, arrays) in rows.items()]}, output)
    temp.replace(cache)
    return rows


def openms_reference(source, dest, tool, input_sha, tool_sha):
    reference = dest / "independent.mzML"
    receipt = dest / "openms-provenance.json"
    invocation = {"input_sha256": input_sha, "openms_sha256": tool_sha,
                  "options": ["-threads", "2"], "environment": tool.get("env", {})}
    if receipt.is_file() and reference.is_file():
        saved = json.loads(receipt.read_text())
        if all(saved.get(key) == value for key, value in invocation.items()):
            export_sha = file_hash(reference)
            if export_sha == saved.get("export_sha256"):
                return 0, export_sha
    # Stage the export separately. An older work directory may link to a shared reference.
    with tempfile.TemporaryDirectory(dir=dest) as directory:
        staged = Path(directory) / reference.name
        with (dest / "openms.log").open("w") as log:
            proc = subprocess.run([tool["path"], "-in", source, "-out", staged, *invocation["options"]],
                                  env={**os.environ, **invocation["environment"]},
                                  stdout=log, stderr=subprocess.STDOUT)
        if proc.returncode:
            return proc.returncode, None
        export_sha = file_hash(staged)
        staged.replace(reference)
        staged_receipt = Path(directory) / receipt.name
        staged_receipt.write_text(json.dumps({**invocation, "export_sha256": export_sha}, indent=2) + "\n")
        staged_receipt.replace(receipt)
        return 0, export_sha


def reusable_candidate(previous, result, output, options, legacy_harness_sha):
    """Verify a candidate export separately from the comparison that consumed it."""
    if previous.get("candidate_exit") != 0 or not output.is_file():
        return False
    if any(previous.get(key) != result[key] for key in ("input_sha256", "binary_sha256")):
        return False
    if "candidate_options" in previous:
        if previous["candidate_options"] != options:
            return False
    elif legacy_harness_sha is None or previous.get("harness_sha256") != legacy_harness_sha:
        return False
    expected = previous.get("candidate_mzml_sha256")
    return bool(expected and expected == file_hash(output))


def check(path, *, args, sha, tool, tool_sha):
    rel = path.relative_to(args.corpus)
    dest = args.work / rel.with_suffix("")
    dest.mkdir(parents=True, exist_ok=True)
    report = dest / "public-result.json"
    input_sha = file_hash(path)
    result = {"file": str(rel), "bytes": path.stat().st_size, "input_sha256": input_sha,
              "binary_sha256": sha, "openms_sha256": tool_sha, "harness_sha256": args.harness_sha}
    try:
        output = dest / "release.mzML"
        reference = dest / "independent.mzML"
        status, ref_sha = openms_reference(path, dest, tool, input_sha, tool_sha)
        result.update(independent_exit=status, independent_mzml_sha256=ref_sha)
        if not args.prepare_reference:
            options = ["--force", "--no-chromatograms"]
            previous = json.loads(report.read_text()) if report.is_file() else {}
            result["candidate_options"] = options
            if reusable_candidate(previous, result, output, options,
                                  args.reuse_candidate_from_harness):
                if (not status and "comparison" in previous and "error" not in previous
                        and all(previous.get(key) == value for key, value in result.items())):
                    return previous
                result.update(candidate_exit=0,
                              candidate_mzml_sha256=previous["candidate_mzml_sha256"])
            else:
                with (dest / "release-export.log").open("w") as log:
                    proc = subprocess.run([args.binary, path, "-o", output, *options],
                                          stdout=log, stderr=subprocess.STDOUT)
                result["candidate_exit"] = proc.returncode
                if proc.returncode == 0:
                    result["candidate_mzml_sha256"] = file_hash(output)
        if result.get("candidate_exit") or result["independent_exit"]:
            raise ValueError("one or both exports failed; see release-export.log and openms.log")
        reference_rows = reference_entities(reference, dest / "openms-primary.json.gz", ref_sha)
        if not args.prepare_reference:
            comparison = compare(reference_rows, entities(output))
            result["comparison"] = comparison
            result["review_required"] = bool(comparison["only_independent"] or comparison["only_candidate"]
                                              or comparison["identical_primary"] != comparison["common"])
    except Exception as exc:
        result["error"] = repr(exc)
    if not args.prepare_reference:
        report.write_text(json.dumps(result, indent=2) + "\n")
    print(rel, result.get("error", "differences to review" if result.get("review_required") else "ok"), flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("work", "corpus", "binary", "tools"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--prepare-reference", action="store_true", help="cache independently decoded OpenMS signatures")
    parser.add_argument("--reuse-candidate-from-harness", metavar="SHA256",
                        help="allow older receipts without recorded options from a known harness "
                             "whose candidate CLI options match this run")
    args = parser.parse_args()
    args.harness_sha = file_hash(Path(__file__))
    with args.binary.open("rb") as source:
        sha = hashlib.file_digest(source, "sha256").hexdigest()
    tool = json.loads(args.tools.read_text())["openms-fileconverter"]
    cases = sorted(args.corpus.rglob("*.mzpeak"), key=lambda p: -p.stat().st_size)
    if not cases:
        raise SystemExit("no mzPeak archives in corpus")
    with ProcessPoolExecutor(args.jobs) as pool:
        results = list(pool.map(partial(check, args=args, sha=sha, tool=tool, tool_sha=file_hash(Path(tool["path"]))), cases, chunksize=1))
    return int(any("error" in r or r.get("review_required", False) for r in results))


if __name__ == "__main__":
    raise SystemExit(main())
