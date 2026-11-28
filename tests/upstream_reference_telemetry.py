"""Adjudicate the unmodified Rust reference exports with their physical TIC columns."""
import argparse
import base64
import hashlib
import json
import struct
import sys
import zipfile
import zlib
from io import BytesIO
from pathlib import Path
from xml.etree import ElementTree as ET

import pyarrow.parquet as pq


def exported_telemetry(xml):
    tic = ET.parse(xml).find(".//{*}chromatogram[@id='TIC']")
    arrays = []
    for array in tic.findall(".//{*}binaryDataArray"):
        params = {p.get("accession"): p for p in array.findall("{*}cvParam")}
        if "MS:1000786" not in params:
            continue
        assert "MS:1000522" in params and "MS:1000574" in params
        raw = zlib.decompress(base64.b64decode(array.findtext("{*}binary"), validate=True))
        role = params["MS:1000786"]
        arrays.append((role.get("value"), role.get("unitAccession"),
                       [n for n, in struct.iter_unpack("<q", raw)]))
    (result,) = arrays
    return result


def physical_telemetry(archive):
    with zipfile.ZipFile(archive) as bundle:
        index = json.loads(bundle.read("mzpeak_index.json"))
        (signal,) = [entry for entry in index["files"]
                     if entry.get("entity_type") == "chromatogram" and entry.get("data_kind") == "data_arrays"]
        raw = bundle.read(signal["name"])
        digest = hashlib.sha512(raw).hexdigest()
        assert digest == signal["checksum"]
        parquet = pq.ParquetFile(BytesIO(raw))
        mapping = json.loads(parquet.metadata.metadata[b"chromatogram_array_index"])
        (role,) = [row for row in mapping["entries"] if row["array_type"] == "MS:1000786"]
        assert role["data_type"] == "MS:1000522"
        prefix, field = role["path"].split(".")
        values = []
        for row in parquet.read().column(prefix).to_pylist():
            part = row[field]
            values.extend(part if isinstance(part, list) else [part])
        assert len(values) == 48 and set(values) == {1, 2}
        return role, values, digest


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("repo", type=Path)
    p.add_argument("work", type=Path)
    p.add_argument("binary", type=Path)
    args = p.parse_args()
    sys.path.insert(0, str(args.repo.resolve() / "tests"))
    from public_reader_e2e import file_hash, entities, compare
    summary = json.loads((args.work / "summary.json").read_text())
    assert summary["candidate_sha256"] == file_hash(args.binary)
    assert summary["reference_commit"] == "d094bc2456a1035ee5ddb4b6c979e9e650b2509b"
    results = []
    for row in summary["cases"]:
        mode = row["mode"]
        case = args.work / mode
        assert row["archive_sha256"] == file_hash(case / "encoded.mzpeak")
        cross = row["same_archive_reader_comparison"]
        assert cross["common"] == 49 and cross["only_independent"] == cross["only_candidate"] == 0
        result = {"mode": mode, "archive_sha256": row["archive_sha256"], "strict_entities": cross["identical_primary"]}
        if mode.startswith("reference-"):
            role, values, digest = physical_telemetry(case / "encoded.mzpeak")
            name, unit, candidate_values = exported_telemetry(case / "candidate.mzML")
            upstream_name, upstream_unit, upstream_values = exported_telemetry(case / "reference.mzML")
            assert (name, unit) == (role["array_name"], role["unit"]) == ("ms level", "UO:0000186")
            assert upstream_name is None
            assert upstream_unit == ("UO:0000186" if mode == "reference-point" else None)
            assert candidate_values == upstream_values == values
            assert cross["identical_primary"] == 48 and cross["trace_differences"] == [
                {"id": "TIC", "class": "chromatogram telemetry",
                 "roles": ['telemetry:["MS:1000786","ms level","UO:0000186"]']}]
            # The omitted label already has an independent physical and numerical check above.
            candidate = entities(case / "candidate.mzML")
            del candidate[("chromatogram", "TIC")][1]['telemetry:["MS:1000786","ms level","UO:0000186"]']
            remaining = compare(entities(case / "reference.mzML"), candidate)
            assert remaining["identical_primary"] == remaining["common"] == 49
            result.update(telemetry_samples_matched=len(values), physical_member_sha512=digest,
                          source_column=role, candidate_label=name, candidate_unit=unit,
                          reference_label=upstream_name, reference_unit=upstream_unit,
                          other_entity_signatures_exact=remaining["identical_primary"])
        else:
            assert row["passed"] and cross["identical_primary"] == 49
        results.append(result)
    assert len(results) == 8 and sum("telemetry_samples_matched" in r for r in results) == 4
    out = {"candidate_sha256": summary["candidate_sha256"], "reference_commit": summary["reference_commit"],
           "raw_receipt_sha256": file_hash(args.work / "summary.json"),
           "adjudicator_sha256": file_hash(Path(__file__)), "passed": True, "cases": results}
    (args.work / "telemetry-adjudication.json").write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()
