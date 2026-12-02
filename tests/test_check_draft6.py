"""Regression tests for tools/check_draft6.py (python -m unittest tests/test_check_draft6.py).

Needs pyarrow + jsonschema and the pinned spec checkout in $MZPEAK_SPEC
(default /tmp/mzpeak-review-spec). Synthetic archives are built per test: one
valid baseline per layout, then one negative control per rule.
"""
import hashlib
import io
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

import numpy as np

import pyarrow as pa
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "tools" / "check_draft6.py"
SPEC = Path(os.environ.get("MZPEAK_SPEC", "/tmp/mzpeak-review-spec"))
BINARY = Path(os.environ.get("MZPEAK_CONVERT", ROOT / "target" / "release" / "mzpeak-convert")).resolve()
sys.path.insert(0, str(TOOL.parent))
import check_draft6  # noqa: E402

U64 = pa.uint64()


def cli_archive(directory, source, *options):
    if not BINARY.is_file():
        raise unittest.SkipTest(f"build the converter or set MZPEAK_CONVERT: {BINARY}")
    archive = directory / "converted.mzpeak"
    subprocess.run([BINARY, ROOT / "tests" / source, "-o", archive, *options], check=True, capture_output=True)
    return archive


def parquet_bytes(table, kv=None, page_index=True, stats=True):
    if kv:
        table = table.replace_schema_metadata({k: json.dumps(v) for k, v in kv.items()})
    sink = io.BytesIO()
    pq.write_table(table, sink, write_page_index=page_index, write_statistics=stats)
    return sink.getvalue()


def entry(path, bf, array_type, data_type, unit=None, rank=None, name="x"):
    return {"context": "spectrum", "path": path, "buffer_format": bf, "array_type": array_type,
            "data_type": data_type, "array_name": name, "unit": unit, "sorting_rank": rank,
            "buffer_priority": "primary"}


def point_table(idx, mz, inten):
    st = pa.StructArray.from_arrays(
        [pa.array(idx, U64), pa.array(mz, pa.float64()), pa.array(inten, pa.float32())],
        names=["spectrum_index", "mz", "intensity"])
    return pa.table({"point": st})


POINT_AI = {"prefix": "point", "entries": [
    entry("point.spectrum_index", "index", "MS:1003870", "MS:1000522", rank=0, name="index array"),
    entry("point.mz", "point", "MS:1000514", "MS:1000523", "MS:1000040", rank=1, name="m/z array"),
    entry("point.intensity", "point", "MS:1000515", "MS:1000521", "MS:1000131", name="intensity array"),
]}


def chunk_table(rows):
    """rows: (idx, start, end, values, intensities)"""
    cols = list(zip(*rows))
    st = pa.StructArray.from_arrays([
        pa.array(cols[0], U64), pa.array(cols[1], pa.float64()), pa.array(cols[2], pa.float64()),
        pa.array(cols[3], pa.list_(pa.float64())), pa.array(["MS:1003089"] * len(rows)),
        pa.array(cols[4], pa.list_(pa.float32()))],
        names=["spectrum_index", "mz_chunk_start", "mz_chunk_end", "mz_chunk_values", "chunk_encoding", "intensity"])
    return pa.table({"chunk": st})


def _mz(path, bf):
    return entry(path, bf, "MS:1000514", "MS:1000523", "MS:1000040", rank=1, name="m/z array")


CHUNK_AI = {"prefix": "chunk", "entries": [
    entry("chunk.spectrum_index", "index", "MS:1003870", "MS:1000522", rank=0, name="index array"),
    _mz("chunk.mz_chunk_start", "chunk_start"), _mz("chunk.mz_chunk_end", "chunk_end"),
    _mz("chunk.mz_chunk_values", "chunk_values"), _mz("chunk.chunk_encoding", "chunk_encoding"),
    entry("chunk.intensity", "chunk_secondary", "MS:1000515", "MS:1000521", "MS:1000131", name="intensity array"),
]}


def metadata_table(index, npoints):
    return pa.table({"index": pa.array(index, U64), "id": pa.array([f"scan={i + 1}" for i in index]),
                     "number_of_data_points": pa.array(npoints, U64)})


def build(path, members, index=None, compress=None, extra=None, packed=True):
    """members: {name: (entity_type, data_kind, bytes)}"""
    files = [{"name": n, "entity_type": e, "data_kind": k, "checksum": hashlib.sha512(b).hexdigest()}
             for n, (e, k, b) in members.items()]
    idx = index or {"files": files, "metadata": {
        "version": "0.9.0",
        "cv_list": [{"id": "MS", "version": "4.1.249", "uri": "http://purl.obolibrary.org/obo/ms/4.1.249/psi-ms.obo"},
                    {"id": "UO", "version": "2026-01-16", "uri": "http://purl.obolibrary.org/obo/uo/releases/2026-01-16/uo.obo"}],
        "software_list": [{"id": "conv", "version": "1", "parameters": [{"accession": "MS:1000799", "name": "custom unreleased software tool"}]}],
        # Required by the Draft 6 index schema (cf1db41): the smallest consistent run, configuration,
        # source file and processing chain.
        "run": {"id": "run", "default_instrument_configuration_id": 0, "default_data_processing_id": "dp",
                "default_source_file_id": "source"},
        "instrument_configuration_list": [{"id": 0, "components": [], "software_id": "conv",
                                           "parameters": [{"accession": "MS:1000031", "name": "instrument model"}]}],
        "file_description": {"contents": [{"accession": "MS:1000579", "name": "MS1 spectrum"}], "source_files": [
            {"id": "source", "name": "input", "location": "file:///input", "parameters": []}]},
        "data_processing_method_list": [{"id": "dp", "methods": [{"order": 1, "software_id": "conv",
                                                                  "parameters": [{"accession": "MS:1000544", "name": "Conversion to mzML"}]}]}],
    }}
    blobs = {n: b for n, (_, _, b) in members.items()}
    blobs.update(extra or {})
    blobs["mzpeak_index.json"] = json.dumps(idx).encode()
    if packed:
        with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as z:
            for n, b in blobs.items():
                z.writestr(zipfile.ZipInfo(n), b, compress_type=(compress or {}).get(n, zipfile.ZIP_STORED))
    else:
        path.mkdir()
        for n, b in blobs.items():
            (path / n).write_bytes(b)
    return idx


def point_members(idx=(0, 0, 1), mz=(100.0, 200.0, 150.0), npts=(2, 1), meta_index=(0, 1), page_index=True, ai=None):
    return {
        "spectra_metadata.parquet": ("spectrum", "metadata", parquet_bytes(metadata_table(list(meta_index), list(npts)))),
        "spectra_data.parquet": ("spectrum", "data_arrays", parquet_bytes(
            point_table(list(idx), list(mz), [1.0] * len(idx)), {"spectrum_array_index": ai or POINT_AI}, page_index=page_index)),
    }


@unittest.skipUnless((SPEC / "schema" / "mzpeak_index.json").is_file(), f"pinned spec not at {SPEC}")
class CheckDraft6(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.spec = check_draft6.Spec(SPEC)

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def run_on(self, members=None, **kw):
        p = self.tmp / ("a" if kw.get("packed") is False else "a.mzpeak")
        build(p, point_members() if members is None else members, **kw)
        return check_draft6.check_archive(p, self.spec)

    def codes(self, r):
        return {e["code"] for e in r["errors"]}

    def assertFails(self, r, code):
        self.assertFalse(r["ok"], r)
        self.assertIn(code, self.codes(r), r["errors"])

    # ---- positive controls
    def test_spec_refs_resolve_offline(self):
        self.assertEqual(self.spec.ref_errors, [])
        self.assertGreater(self.spec.n_refs, 10)

    def test_valid_point(self):
        r = self.run_on()
        self.assertTrue(r["ok"], r["errors"])
        c = r["counts"]
        self.assertEqual(c["members_hashed"], 2)
        self.assertGreater(c["column_chunks_checked"], 0)
        self.assertEqual(c["counts_checked:spectrum:data_arrays"], 2)
        self.assertEqual(c["signal_rows_scanned"], 3)

    def test_valid_unpacked_directory(self):
        self.assertTrue(self.run_on(packed=False)["ok"])

    def test_valid_chunk(self):
        m = {"spectra_metadata.parquet": point_members()["spectra_metadata.parquet"],
             "spectra_data.parquet": ("spectrum", "data_arrays", parquet_bytes(chunk_table([
                 (0, 100.0, 110.0, [5.0], [1.0, 2.0]), (0, 110.0, 120.0, [], []), (1, 50.0, 60.0, [], [3.0])]),
                 {"spectrum_array_index": CHUNK_AI}))}
        r = self.run_on(m)
        self.assertTrue(r["ok"], r["errors"])
        self.assertEqual(r["counts"]["counts_checked:spectrum:data_arrays"], 2)

    def test_null_marked_mz_is_valid(self):
        m = point_members(idx=(0, 0, 0, 1), mz=(None, 100.0, None, 150.0), npts=(3, 1))
        self.assertTrue(self.run_on(m)["ok"])

    def test_unlisted_member_only_warns(self):
        r = self.run_on(extra={"notes.txt": b"hi"})
        self.assertTrue(r["ok"], r["errors"])
        self.assertIn("member_unlisted", {w["code"] for w in r["warnings"]})

    def test_metadata_only_archive_is_valid(self):
        m = {"spectra_metadata.parquet": ("spectrum", "metadata", parquet_bytes(metadata_table([], [])))}
        self.assertTrue(self.run_on(m)["ok"])

    def test_absent_index_entry_and_rank0_axis(self):
        # Historical archives had no descriptor for the entity index.
        ai = {"prefix": "point", "entries": [dict(e, sorting_rank=0 if e["path"] == "point.mz" else None)
                                             for e in POINT_AI["entries"][1:]]}
        r = self.run_on(point_members(ai=ai))
        self.assertFails(r, "entity_index_entry_absent")
        self.assertFails(self.run_on(point_members(ai=ai, mz=(200.0, 100.0, 150.0))), "sorting_rank_order")

    # ---- negative controls
    def test_index_column_type(self):
        st = pa.StructArray.from_arrays([pa.array([0], pa.int64()), pa.array([1.0]), pa.array([1.0], pa.float32())],
                                        names=["spectrum_index", "mz", "intensity"])
        m = point_members(npts=(1, 0))
        m["spectra_data.parquet"] = ("spectrum", "data_arrays", parquet_bytes(pa.table({"point": st}), {"spectrum_array_index": POINT_AI}))
        self.assertFails(self.run_on(m), "entity_index_type")

    def test_deflated_member(self):
        self.assertFails(self.run_on(compress={"spectra_data.parquet": zipfile.ZIP_DEFLATED}), "zip_not_stored")

    def test_checksum(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        idx["files"][0]["checksum"] = "0" * 128
        build(p, point_members(), index=idx)
        self.assertFails(check_draft6.check_archive(p, self.spec), "checksum_mismatch")

    def test_missing_member(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        idx["files"].append(dict(idx["files"][0], name="gone.parquet"))
        build(p, point_members(), index=idx)
        self.assertFails(check_draft6.check_archive(p, self.spec), "member_missing")

    def test_index_schema(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        idx["metadata"]["version"] = "1.0"
        build(p, point_members(), index=idx)
        self.assertFails(check_draft6.check_archive(p, self.spec), "index_schema")

    def test_declared_imaging_profile(self):
        xy = {"position_x": [50, None], "position_y": [14, None]}
        mappings = [{"path": f"position_{axis}", "accession": f"IMS:100005{i}", "name": f"position {axis}"}
                    for i, axis in enumerate("xyz")]
        cv_uri = "https://raw.githubusercontent.com/imzML/imzML/" + "d" * 40 + "/imagingMS.obo"
        grid = [{"accession": f"IMS:100004{i}", "name": "max count of pixels " + axis, "value": value}
                for i, axis, value in [(2, "x", 3), (3, "y", "3")]]
        pixel = {"accession": "IMS:1000046", "name": "pixel size (x)", "value": 2.5, "unit": "UO:0000017"}

        def build_image(positions=xy, mapping=None, settings=None, uri=cv_uri, declare=True):
            table = pa.table({"source_index": pa.array([0, 1], U64),
                              **{col: pa.array(values) for col, values in positions.items()}})
            members = {"meta.parquet": ("spectrum", "metadata", parquet_bytes(metadata_table([0, 1], [0, 0]))),
                       "scan.parquet": ("spectrum", "scans", parquet_bytes(table))}
            p = self.tmp / "image.mzpeak"
            idx = build(p, members)
            idx["files"][1]["column_mapping"] = mapping if mapping is not None else mappings[:2]
            idx["metadata"]["cv_list"].append({"id": "IMS", "uri": uri, "version": "1.1.0"})
            idx["metadata"]["imaging"] = {"is_imaging": declare}
            idx["metadata"]["scan_settings_list"] = [
                {"id": f"grid{i}", "parameters": params}
                for i, params in enumerate(settings if settings is not None else [grid + [pixel]])]
            build(p, members, index=idx)
            return check_draft6.check_archive(p, self.spec)

        good = build_image()
        self.assertTrue(good["ok"], good["errors"])
        self.assertEqual(good["counts"]["imaging_positioned_scans"], 1)
        z = build_image(positions={**xy, "position_z": [22, None]}, mapping=mappings)
        self.assertTrue(z["ok"], z["errors"])
        for invalid, code in (
            ({"uri": cv_uri.replace("d" * 40, "main")}, "imaging_cv"),
            ({"settings": []}, "imaging_grid_count"),
            ({"settings": [grid, grid]}, "imaging_grid_count"),
            ({"settings": [[grid[0]], [grid[1]]]}, "imaging_grid_axes"),
            ({"settings": [[grid[0], {**grid[1], "value": 0}]]}, "imaging_pixel_count"),
            ({"settings": [[grid[0], {**grid[1], "value": 1.5}]]}, "imaging_pixel_count"),
            ({"settings": [grid + [{**pixel, "unit": None}]]}, "imaging_length_unit"),
            ({"mapping": mappings[:1]}, "imaging_position_mapping"),
            ({"positions": {"position_x": [1, None]}}, "imaging_position_type"),
            ({"positions": {**xy, "position_z": [1.1, None]}, "mapping": mappings}, "imaging_position_type"),
            ({"positions": {**xy, "position_y": [None, 1]}}, "imaging_position_pair"),
            ({"positions": {"position_x": [None, None], "position_y": [None, None]}}, "imaging_no_positions"),
        ):
            with self.subTest(code=code):
                self.assertFails(build_image(**invalid), code)
        inactive = build_image(positions={}, settings=[], mapping=[], declare=False)
        self.assertTrue(inactive["ok"], inactive["errors"])

    def test_imaging_length_unit_ancestry(self):
        obo = self.tmp / "length.obo"
        obo.write_text("[Term]\nid: UO:0000001\n[Term]\nid: UO:0000017\nis_a: UO:0000001\n"
                       "[Term]\nid: UO:0000010\n")
        ontology = check_draft6.SignalOntology([obo])
        for unit, error in [("UO:0000017", False), ("UO:0000010", True), ("UO:9999999", True)]:
            report = check_draft6.Report("image")
            meta = {"scan_settings_list": [{"parameters": [{"accession": "IMS:1000044", "unit": unit}]}]}
            check_draft6.check_imaging_grid(meta, ontology, report)
            self.assertEqual(any(e["code"] == "imaging_length_unit" for e in report.errors), error)

    def test_entity_processing_id_only_records_overrides(self):
        for entity in ("spectrum", "wavelength_spectrum", "chromatogram"):
            for reference, redundant in [(None, False), ("specific", False), ("default", True)]:
                with self.subTest(entity=entity, reference=reference):
                    table = metadata_table([0], [0]).append_column(
                        "data_processing_id", pa.array([reference], type=pa.string()))
                    members = {"rows.parquet": (entity, "metadata", parquet_bytes(table))}
                    path = self.tmp / "processing.mzpeak"
                    idx = build(path, members)
                    idx["metadata"]["run"] = {"id": "run", "default_data_processing_id": "default",
                                              "default_instrument_configuration_id": 0, "default_source_file_id": "source"}
                    idx["metadata"]["instrument_configuration_list"] = [
                        {"id": 0, "components": [], "parameters": [], "software_id": "conv"}]
                    idx["metadata"]["file_description"] = {"contents": [], "source_files": [
                        {"id": "source", "name": "input", "location": "file:///input", "parameters": []}]}
                    idx["metadata"]["data_processing_method_list"] = [
                        {"id": value, "methods": [{"order": 1, "software_id": "conv",
                                                   "parameters": []}]} for value in ("default", "specific")
                    ]
                    build(path, members, index=idx)
                    report = check_draft6.check_archive(path, self.spec)
                    self.assertEqual(self.codes(report), {"redundant_processing_id"} if redundant else set(),
                                     report["errors"])

    def test_duplicate_id_and_dangling_reference(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        sw = idx["metadata"]["software_list"]
        sw.append(dict(sw[0]))
        idx["metadata"]["data_processing_method_list"] = [{"id": "dp", "methods": [
            {"order": 1, "software_id": "nope", "parameters": []}]}]
        build(p, point_members(), index=idx)
        r = check_draft6.check_archive(p, self.spec)
        self.assertFails(r, "id_duplicate")
        self.assertIn("fk_unresolved", self.codes(r))

    def test_used_cv_requires_an_identifiable_snapshot(self):
        p = self.tmp / "cv.mzpeak"
        idx = build(p, point_members())
        cv = idx["metadata"]["cv_list"][0]
        for version, uri in [("unknown", "https://purl.example/ms.obo"),
                             ("4.0", "https://raw.githubusercontent.com/example/cv/main/ms.obo")]:
            with self.subTest(version=version):
                cv.update(version=version, uri=uri)
                build(p, point_members(), index=idx)
                self.assertFails(check_draft6.check_archive(p, self.spec), "cv_release")

    def test_converter_declares_the_pinned_uo_release(self):
        path = cli_archive(self.tmp, "fixtures/imaging/Synthetic_DeclaredGrid.imzML")
        with zipfile.ZipFile(path) as archive:
            index = json.loads(archive.read("mzpeak_index.json"))
        declarations = [(cv["uri"], cv["version"]) for cv in index["metadata"]["cv_list"] if cv["id"] == "UO"]
        self.assertEqual(
            declarations,
            [("http://purl.obolibrary.org/obo/uo/releases/2026-01-16/uo.obo", "2026-01-16")],
        )

    def test_undeclared_cv_prefix(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        idx["metadata"]["cv_list"] = idx["metadata"]["cv_list"][:1]  # drop UO; nothing uses it -> still ok
        build(p, point_members(), index=idx)
        self.assertTrue(check_draft6.check_archive(p, self.spec)["ok"])
        idx["metadata"]["cv_list"] = []
        build(p, point_members(), index=idx)
        self.assertFails(check_draft6.check_archive(p, self.spec), "cv_undeclared")

    def test_signal_ontology_mutations(self):
        ms = self.tmp / "psi-ms.obo"
        uo = self.tmp / "uo.obo"
        ms.write_text("""format-version: 1.2

[Term]
id: MS:1000513

[Term]
id: MS:1000514
is_a: MS:1000513 ! binary data array

[Term]
id: MS:1000515
is_a: MS:1000513

[Term]
id: MS:1003870
is_a: MS:1000513

[Term]
id: MS:1000518

[Term]
id: MS:1000531

[Term]
id: MS:1000799
is_a: MS:1000531

[Term]
id: MS:1000521
is_a: MS:1000518

[Term]
id: MS:1000522
is_a: MS:1000518

[Term]
id: MS:1000523
alt_id: MS:1900523
is_a: MS:1000518 {source="fixture"} ! binary data type

[Term]
id: MS:1000040
is_a: UO:0000000

[Term]
id: MS:1000043
is_a: UO:0000000

[Term]
id: MS:1000131
is_a: MS:1000043

[Term]
id: MS:1900521
is_a: MS:1000518
is_obsolete: true ! obsolete test term

[Term]
id: MS:1000524

[Term]
id: MS:1000579
is_a: MS:1000524 ! data file content

[Term]
id: MS:1000031

[Term]
id: MS:1000452

[Term]
id: MS:1000544
is_a: MS:1000452 ! data transformation

[Typedef]
id: MS:1900998
""", encoding="utf-8")
        uo.write_text("""[Term]
id: UO:0000000

[Term]
id: UO:0000031
is_a: UO:0000000
""", encoding="utf-8")
        p = self.tmp / "ontology.mzpeak"
        ontology = check_draft6.SignalOntology([ms, uo])
        for field, term, expected in [
            ("data_type", "MS:1900523", None),  # an alias of the 64-bit dtype
            ("unit", "UO:0000031", None),
            ("data_type", "MS:1000514", "cv_term_ancestry"),
            ("array_type", "MS:1000523", "cv_term_ancestry"),
            ("unit", "MS:1000514", "cv_term_ancestry"),
            ("data_type", "MS:1900521", "cv_term_obsolete"),
            ("data_type", "MS:1900998", "cv_term_unknown"),  # a Typedef, not a Term
        ]:
            with self.subTest(field=field, term=term):
                ai = {"prefix": "point", "entries": [dict(e) for e in POINT_AI["entries"]]}
                ai["entries"][1][field] = term
                build(p, point_members(ai=ai))
                self.assertTrue(check_draft6.check_archive(p, self.spec)["ok"])
                result = check_draft6.check_archive(p, self.spec, ontology)
                if expected:
                    self.assertFails(result, expected)
                else:
                    self.assertTrue(result["ok"], result["errors"])

        ai = {"prefix": "point", "entries": [dict(e) for e in POINT_AI["entries"]]}
        ai["entries"][1]["unit"] = "UO:0000031"
        build(p, point_members(ai=ai))
        self.assertFails(check_draft6.check_archive(p, self.spec, check_draft6.SignalOntology([ms])),
                         "cv_ontology_missing")
        completed = subprocess.run(
            [sys.executable, str(TOOL), "--spec", str(SPEC), "--obo", str(ms), "--obo", str(uo), str(p)],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)

    def test_software_name_uses_exactly_one_descendant_accession(self):
        obo = self.tmp / "software.obo"
        obo.write_text("[Term]\nid: MS:1000531\n\n"
                       "[Term]\nid: MS:1000799\nis_a: MS:1000531\n")
        ontology = check_draft6.SignalOntology([obo])
        named = {"accession": "MS:1000799", "name": "local label"}
        extra = {"name": "Example acquisition tool"}
        for params, expected in [([extra, named], True), ([extra], False),
                                 ([named, named], False), ([{"accession": "MS:1000531"}], False)]:
            with self.subTest(params=params):
                p = self.tmp / "software.mzpeak"
                idx = build(p, {})
                idx["metadata"]["software_list"][0]["parameters"] = params
                build(p, {}, index=idx)
                result = check_draft6.check_archive(p, self.spec, ontology)
                self.assertEqual("software_name_cardinality" not in self.codes(result), expected)

    def test_contact_schema_policy_and_literal_mapping_are_adjudicated_separately(self):
        obo = self.tmp / "contact.obo"
        obo.write_text("[Term]\nid: MS:1000586\n\n[Term]\nid: MS:1000590\n")
        ontology = check_draft6.SignalOntology([obo])
        rule = next(r for r in self.spec.schemas["semantic_rules"]["cv_mapping_rule_list"]
                    if r["id"] == "contact_must")
        for params, error in [([], False), ([{"accession": "MS:1000586"}], True),
                              ([{"accession": "MS:1000586"}, {"accession": "MS:1000590"}], True)]:
            with self.subTest(params=params):
                contact = {"contact_name": "Name", "contact_affiliation": "Institute", "parameters": params}
                index = {"metadata": {"file_description": {"contacts": [contact]}}}
                rep = check_draft6.Report("contact")
                ontology.check_file_rules(index, [rule], rep)
                path = self.tmp / "contact.mzpeak"
                idx = build(path, {})
                idx["metadata"]["file_description"] = {"contents": [], "source_files": [], "contacts": [contact]}
                build(path, {}, index=idx)
                self.assertEqual("contact_dedicated_fields" in self.codes(check_draft6.check_archive(path, self.spec)), error)
                self.assertEqual([w["code"] for w in rep.warnings], ["contact_mapping_conflict"])
                self.assertIn(f"satisfied={len(params) == 2}", rep.warnings[0]["message"])

    def test_component_rule_checks_every_matching_scope(self):
        obo = self.tmp / "components.obo"
        obo.write_text("[Term]\nid: MS:1000443\n\n"
                       "[Term]\nid: MS:1000484\nis_a: MS:1000443\n")
        ontology = check_draft6.SignalOntology([obo])
        rule = next(r for r in self.spec.schemas["semantic_rules"]["cv_mapping_rule_list"]
                    if r["id"] == "analyzer_must")
        components = [{"component_type": "analyzer", "parameters": [{"accession": "MS:1000484"}]},
                      {"component_type": "detector", "parameters": []},
                      {"component_type": "analyzer", "parameters": []}]
        index = {"metadata": {"instrument_configuration_list": [{"components": components}]}}
        rep = check_draft6.Report("example")
        ontology.check_file_rules(index, [rule], rep)
        self.assertEqual(rep.counts["file_rule:analyzer_must"], 2)
        self.assertEqual(len(rep.errors), 1)
        self.assertIn("components[2]", rep.errors[0]["message"])
        components[2]["parameters"].append({"accession": "MS:1000443"})
        rep = check_draft6.Report("example")
        ontology.check_file_rules(index, [rule], rep)
        self.assertEqual(rep.errors, [])

    def test_missing_page_index(self):
        self.assertFails(self.run_on(point_members(page_index=False)), "no_column_index")

    def test_rank_order(self):
        self.assertFails(self.run_on(point_members(mz=(200.0, 100.0, 150.0))), "sorting_rank_order")

    def test_entity_index_order(self):
        self.assertFails(self.run_on(point_members(idx=(1, 0, 0), npts=(2, 1))), "entity_index_order")

    def test_entity_index_fk(self):
        self.assertFails(self.run_on(point_members(idx=(0, 0, 7))), "fk_entity_index")

    def test_metadata_index_sequence(self):
        self.assertFails(self.run_on(point_members(meta_index=(0, 2))), "metadata_index_sequence")

    def test_point_count_mismatch(self):
        self.assertFails(self.run_on(point_members(npts=(5, 1))), "count_mismatch")

    def test_mixed_layout(self):
        ai = json.loads(json.dumps(POINT_AI))
        ai["entries"][2]["buffer_format"] = "chunk_secondary"
        self.assertFails(self.run_on(point_members(ai=ai)), "layout_mixed")

    def test_array_index_path_missing(self):
        ai = json.loads(json.dumps(POINT_AI))
        ai["entries"][2]["path"] = "point.nope"
        self.assertFails(self.run_on(point_members(ai=ai)), "array_path_missing")

    def test_chunk_overlap(self):
        m = {"spectra_metadata.parquet": ("spectrum", "metadata", parquet_bytes(metadata_table([0], [2]))),
             "spectra_data.parquet": ("spectrum", "data_arrays", parquet_bytes(chunk_table([
                 (0, 100.0, 120.0, [], [1.0]), (0, 110.0, 130.0, [], [1.0])]), {"spectrum_array_index": CHUNK_AI}))}
        self.assertFails(self.run_on(m), "chunk_order")

    def test_source_index_fk(self):
        m = point_members()
        m["spectra_metadata_scans.parquet"] = ("spectrum", "scans", parquet_bytes(
            pa.table({"source_index": pa.array([0, 9], U64)})))
        self.assertFails(self.run_on(m), "fk_source_index")

    def test_broken_spec_ref_exits_2(self):
        spec = self.tmp / "spec"
        shutil.copytree(SPEC / "schema", spec / "schema")
        s = json.loads((spec / "schema" / "mzpeak_index.json").read_text())
        s["properties"]["metadata"]["$ref"] = "#/definitions/nope"
        (spec / "schema" / "mzpeak_index.json").write_text(json.dumps(s))
        p = self.tmp / "a.mzpeak"
        build(p, point_members())
        out = self.tmp / "r.json"
        rc = subprocess.run([sys.executable, str(TOOL), "--spec", str(spec), "--json", str(out), str(p)],
                            capture_output=True).returncode
        self.assertEqual(rc, 2)
        self.assertTrue(json.loads(out.read_text())["spec_ref_errors"])

    def test_cli_exit_codes(self):
        good, bad = self.tmp / "g.mzpeak", self.tmp / "b.mzpeak"
        build(good, point_members())
        build(bad, point_members(npts=(9, 9)))
        run = lambda *a: subprocess.run([sys.executable, str(TOOL), "--spec", str(SPEC), *map(str, a)],
                                        capture_output=True).returncode
        self.assertEqual(run(good), 0)
        self.assertEqual(run(good, bad), 1)

    # ---- actual CLI outputs from the committed fixtures
    def test_real_truncated_fails(self):
        archive = cli_archive(self.tmp, "fixtures/tiny.pwiz.1.1.mzML")
        with archive.open("r+b") as stream:
            stream.truncate(archive.stat().st_size // 2)
        self.assertFalse(check_draft6.check_archive(archive, self.spec)["ok"])

    def test_real_default_reports_counts(self):
        r = check_draft6.check_archive(cli_archive(self.tmp, "fixtures/tiny.pwiz.1.1.mzML"), self.spec)
        self.assertGreater(r["counts"].get("column_chunks_checked", 0), 0, r)
        self.assertGreater(r["counts"].get("members_hashed", 0), 0, r)



# ---------------------------------------------------------------- --deep-signal

F64, F32, LF64, LF32, LU8 = pa.float64(), pa.float32(), pa.large_list(pa.float64()), pa.large_list(pa.float32()), pa.large_list(pa.uint8())
DELTA, BASIC, NPL, GRID, SLOF = "MS:1003089", "MS:1000576", "MS:1002312", "MS:1003826", "MS:1002314"
GRID_T = pa.struct([pa.field("grid_type", pa.large_string(), False),
                    pa.field("parameters", pa.large_list(pa.field("item", pa.float64(), False)), False),
                    pa.field("indices", pa.large_list(pa.field("item", pa.uint32(), False)), False)])
try:
    import pynumpress
except ImportError:
    pynumpress = None


def mz_entry(path, bf, transform=None):
    e = _mz(path, bf)
    e["sorting_rank"] = 1 if bf == "chunk_values" else None
    e["transform"] = transform
    return e


def chunk_entries(*extra):
    return [entry("chunk.spectrum_index", "index", "MS:1003870", "MS:1000522", rank=0, name="index array"),
            mz_entry("chunk.mz_chunk_start", "chunk_start"), mz_entry("chunk.mz_chunk_end", "chunk_end"),
            mz_entry("chunk.mz_chunk_values", "chunk_values"), mz_entry("chunk.chunk_encoding", "chunk_encoding"),
            entry("chunk.intensity", "chunk_secondary", "MS:1000515", "MS:1000521", "MS:1000131", name="intensity array"),
            *extra]


def delta_cols():
    """Two spectra: 0 = chunks [100, 100.5, 101] + singleton [101.5]; 1 = [200, 200.25] (zero flanks)."""
    return {"spectrum_index": (U64, [0, 0, 1]), "mz_chunk_start": (F64, [100.0, 101.5, 200.0]),
            "mz_chunk_end": (F64, [101.0, 101.5, 200.25]), "mz_chunk_values": (LF64, [[0.5, 0.5], [], [0.25]]),
            "chunk_encoding": (pa.string(), [DELTA] * 3), "intensity": (LF32, [[0.0, 2.0, 0.0], [4.0], [0.0, 0.0]])}


DECODED = [[100.0, 100.5, 101.0], [101.5], [200.0, 200.25]]


def slof_bytes(n):  # 8-byte fixed point, then 2 bytes per value; length is all the audit needs
    return list(struct.pack(">d", 1000.0)) + [1, 0] * n


@unittest.skipUnless((SPEC / "schema" / "mzpeak_index.json").is_file(), f"pinned spec not at {SPEC}")
class DeepSignal(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.spec = check_draft6.Spec(SPEC)

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def deep(self, cols, entries=None, npts=(4, 2), deep=True, **kw):
        st = pa.StructArray.from_arrays([pa.array(v, t) for t, v in cols.values()], names=list(cols))
        members = {
            "spectra_metadata.parquet": ("spectrum", "metadata", parquet_bytes(metadata_table(list(range(len(npts))), list(npts)))),
            "spectra_data.parquet": ("spectrum", "data_arrays", parquet_bytes(
                pa.table({"chunk": st}), {"spectrum_array_index": {"prefix": "chunk", "entries": entries or chunk_entries()}})),
        }
        p = self.tmp / f"{len(list(self.tmp.iterdir()))}.mzpeak"
        build(p, members)
        self.last = p
        return check_draft6.check_archive(p, self.spec, deep=deep, **kw)

    def assertDeepPass(self, r):
        self.assertTrue(r["ok"], r["errors"])
        self.assertEqual(r["deep_signal"]["status"], "pass", r["deep_signal"])
        self.assertEqual(r["deep_signal"]["unchecked_items"], 0)
        self.assertGreater(r["counts"]["deep_chunks_audited"], 0)

    def assertDeepFails(self, r, code):
        self.assertFalse(r["ok"])
        self.assertEqual(r["deep_signal"]["status"], "fail")
        self.assertIn(code, {e["code"] for e in r["errors"]}, r["errors"])

    def assertIncomplete(self, r, reason):
        self.assertFalse(r["ok"], "unchecked chunks must never count as a pass")
        self.assertEqual(r["n_errors"], 0, r["errors"])
        self.assertEqual(r["deep_signal"]["status"], "incomplete")
        self.assertTrue(any(k.startswith(f"deep_unchecked:{reason}") for k in r["counts"]), r["counts"])

    # ---- positive controls, one per encoding
    def test_delta_f64_with_f32_secondary_singleton_and_zero_flanks(self):
        r = self.deep(delta_cols())
        self.assertDeepPass(r)
        self.assertEqual(r["deep_signal"]["files"]["spectra_data.parquet"]["parallel_lengths_checked"], 3)

    def test_deep_is_opt_in(self):
        self.assertNotIn("deep_signal", self.deep(delta_cols(), deep=False))

    def test_basic_encoding(self):
        c = delta_cols()
        c["chunk_encoding"] = (pa.string(), [BASIC] * 3)
        c["mz_chunk_values"] = (LF64, [[100.5, 101.0], [], [200.25]])
        self.assertDeepPass(self.deep(c))

    def test_f32_main_axis(self):
        c = delta_cols()
        for k in ("mz_chunk_start", "mz_chunk_end"):
            c[k] = (F32, c[k][1])
        c["mz_chunk_values"] = (LF32, c["mz_chunk_values"][1])
        self.assertDeepPass(self.deep(c))

    def numpress_cols(self, decoded=DECODED):
        c = delta_cols()
        c["mz_chunk_values"] = (LF64, [None] * 3)
        c["chunk_encoding"] = (pa.string(), [NPL] * 3)
        enc = [pynumpress.encode_linear(np.array(v), pynumpress.optimal_linear_fixed_point(np.array(v))).tolist()
               for v in decoded]
        c["mz_numpress_linear_bytes"] = (LU8, enc)
        return c, chunk_entries(mz_entry("chunk.mz_numpress_linear_bytes", "chunk_transform", NPL))

    @unittest.skipIf(pynumpress is None, "pynumpress not installed")
    def test_numpress_linear_including_12_byte_singleton(self):
        c, e = self.numpress_cols()
        self.assertEqual(len(c["mz_numpress_linear_bytes"][1][1]), 12)
        self.assertDeepPass(self.deep(c, e))

    @unittest.skipIf(pynumpress is None, "pynumpress not installed")
    def test_numpress_without_decoder_is_incomplete_not_pass(self):
        c, e = self.numpress_cols()
        with mock.patch.object(check_draft6, "pynumpress", None):
            r = self.deep(c, e)
        self.assertIncomplete(r, "numpress_decoder_unavailable")
        self.assertIsNone(r["deep_signal"]["numpress_decoder"])

    @unittest.skipIf(pynumpress is None, "pynumpress not installed")
    def test_numpress_one_secondary_length(self):
        c, e = self.numpress_cols()
        c["intensity"][1][2] = [0.0]
        self.assertDeepFails(self.deep(c, e, npts=(4, 2)), "deep_parallel_length")

    def grid_cols(self, model, params, abs_idx):
        a, b, s = params
        f = (lambda i: (a + b * i) / s) if model == "MS:1003824" else (lambda i: (a + b * i) ** 2 / s)
        c = delta_cols()
        c["mz_chunk_values"] = (LF64, [None] * 3)
        c["chunk_encoding"] = (pa.string(), [GRID] * 3)
        c["mz_chunk_start"] = (F64, [f(ix[0]) for ix in abs_idx])
        c["mz_chunk_end"] = (F64, [f(ix[-1]) for ix in abs_idx])
        c["mz_grid"] = (GRID_T, [{"grid_type": model, "parameters": list(params),
                                  "indices": [ix[0]] + list(np.diff(ix))} for ix in abs_idx])
        return c, chunk_entries(mz_entry("chunk.mz_grid", "chunk_transform", GRID))

    def test_grid_linear_and_square_root(self):
        idx = [[0, 2, 4], [6], [400, 401]]
        self.assertDeepPass(self.deep(*self.grid_cols("MS:1003824", (100.0, 0.25, 1.0), idx)))
        self.assertDeepPass(self.deep(*self.grid_cols("MS:1003825", (10.0, 0.001, 2.0), idx)))

    def test_grid_wrong_scale_fails_bounds(self):
        c, e = self.grid_cols("MS:1003825", (10.0, 0.001, 2.0), [[0, 2, 4], [6], [400, 401]])
        c["mz_grid"][1][0]["parameters"] = [10.0, 0.001]  # scale dropped: the historical writer bug
        self.assertDeepFails(self.deep(c, e), "deep_start")

    def test_grid_unknown_model_checks_length_only(self):
        c, e = self.grid_cols("MS:1003824", (100.0, 0.25, 1.0), [[0, 2, 4], [6], [400, 401]])
        for g in c["mz_grid"][1]:
            g["grid_type"] = "MS:1999999"
        self.assertIncomplete(self.deep(c, e), "grid_model_unknown:MS:1999999")
        c["intensity"][1][0] = [1.0, 2.0]
        self.assertDeepFails(self.deep(c, e), "deep_parallel_length")

    def test_grid_one_secondary_length(self):
        c, e = self.grid_cols("MS:1003824", (100.0, 0.25, 1.0), [[0, 2, 4], [6], [400, 401]])
        c["intensity"][1][2] = [0.0, 0.0, 0.0]
        self.assertDeepFails(self.deep(c, e, npts=(4, 2)), "deep_parallel_length")

    def test_separately_annotated_secondary_transform_and_absent_placeholder(self):
        c = delta_cols()
        c["intensity"] = (LF32, [None] * 3)  # placeholder; the SLOF column carries the intensities
        c["intensity_numpress_slof_bytes"] = (LU8, [slof_bytes(3), slof_bytes(1), slof_bytes(2)])
        e = chunk_entries(dict(entry("chunk.intensity_numpress_slof_bytes", "chunk_transform", "MS:1000515",
                                     "MS:1000521", "MS:1000131", name="intensity array"), transform=SLOF))
        self.assertDeepPass(self.deep(c, e))
        c["intensity_numpress_slof_bytes"][1][2] = slof_bytes(3)
        self.assertDeepFails(self.deep(c, e), "deep_parallel_length")
        c["intensity_numpress_slof_bytes"][1][2] = slof_bytes(2)[:-1]  # odd byte count
        self.assertDeepFails(self.deep(c, e), "deep_corrupt")

    def test_unknown_secondary_transform_is_incomplete(self):
        c = delta_cols()
        c["intensity_vendor_bytes"] = (LU8, [[1, 2, 3]] * 3)
        e = chunk_entries(dict(entry("chunk.intensity_vendor_bytes", "chunk_transform", "MS:1000515",
                                     "MS:1000521", "MS:1000131", name="intensity array"), transform="MS:4999999"))
        self.assertIncomplete(self.deep(c, e), "transform_unknown:MS:4999999")

    def test_ion_mobility_absent_for_one_entity_but_not_half_an_entity(self):
        c = delta_cols()
        c["mean_inverse_reduced_ion_mobility"] = (LF64, [[1.0, 1.1, 1.2], [1.3], None])
        e = chunk_entries(entry("chunk.mean_inverse_reduced_ion_mobility", "chunk_secondary", "MS:1003006",
                                "MS:1000523", "MS:1002814", name="mean inverse reduced ion mobility array"))
        self.assertDeepPass(self.deep(c, e))
        c["mean_inverse_reduced_ion_mobility"][1][1] = None
        self.assertDeepFails(self.deep(c, e), "deep_partial_array")

    def test_null_marked_delta(self):
        c = {"spectrum_index": (U64, [0]), "mz_chunk_start": (F64, [100.0]), "mz_chunk_end": (F64, [102.5]),
             "mz_chunk_values": (LF64, [[0.5, None, None, 102.0, 0.5]]), "chunk_encoding": (pa.string(), [DELTA]),
             "intensity": (LF32, [[1.0, 2.0, None, None, 3.0, 4.0]])}
        r = self.deep(c, npts=(6,))
        self.assertDeepPass(r)
        self.assertEqual(r["deep_signal"]["files"]["spectra_data.parquet"]["chunks_null_marked"], 1)
        c["mz_chunk_values"] = (LF64, [[0.5, None, None, None, 102.0, 0.5]])
        c["intensity"] = (LF32, [[1.0, 2.0, None, None, None, 3.0, 4.0]])
        self.assertDeepFails(self.deep(c, npts=(7,)), "deep_null_run")

    def test_unknown_encoding_is_incomplete_and_prefix_must_be_declared(self):
        c = delta_cols()
        c["chunk_encoding"][1][2] = "MS:4999999"
        r = self.deep(c)
        self.assertIncomplete(r, "encoding_unknown:MS:4999999")
        self.assertIn("deep_unchecked:main_axis_unknown", r["counts"])
        c["chunk_encoding"][1][2] = "ZZ:0000001"
        self.assertIn("cv_undeclared", {e["code"] for e in self.deep(c)["errors"]})

    def test_sample_limit_only_when_explicit(self):
        r = self.deep(delta_cols(), deep_max_chunks=1)
        self.assertIncomplete(r, "sample_limit")
        self.assertEqual(r["counts"]["deep_unchecked:sample_limit"], 2)

    # ---- measurement mutations
    def test_measurement_mutations(self):
        for mutate, code in [
            (lambda c: c["mz_chunk_end"][1].__setitem__(0, 101.1), "deep_end"),
            (lambda c: c["mz_chunk_values"][1].__setitem__(0, [0.5, -0.1]), "deep_order"),
        ]:
            c = delta_cols()
            mutate(c)
            self.assertDeepFails(self.deep(c), code)
        c = delta_cols()
        c["chunk_encoding"] = (pa.string(), [BASIC] * 3)
        c["mz_chunk_values"] = (LF64, [[100.5, 105.0], [], [200.25]])
        self.assertDeepFails(self.deep(c), "deep_bounds")
        c["mz_chunk_values"] = (LF64, [[100.5, 101.0], [], [200.25]])
        c["mz_chunk_end"][1][0] = 101.2  # every value inside the bounds, but the end is not the last point
        self.assertDeepFails(self.deep(c), "deep_end")

    def test_only_one_secondary_length_changed(self):
        """The count gate sums one array; the deep audit must catch the shifted chunk."""
        c = delta_cols()
        c["intensity"][1][0] = [0.0, 2.0, 0.0, 7.0]
        r = self.deep(c, npts=(5, 2), deep=False)
        self.assertTrue(r["ok"], r["errors"])  # the shallow gate is blind to this
        self.assertDeepFails(self.deep(c, npts=(5, 2)), "deep_parallel_length")

    def test_cli_exit_codes(self):
        run = lambda *a: subprocess.run([sys.executable, str(TOOL), "--spec", str(SPEC), "--deep-signal", *map(str, a)],
                                        capture_output=True, text=True)
        self.deep(delta_cols())
        good = self.last
        c = delta_cols()
        c["chunk_encoding"][1][2] = "MS:4999999"
        self.deep(c)
        unk = self.last
        c = delta_cols()
        c["intensity"][1][0] = [0.0, 2.0, 0.0, 7.0]
        self.deep(c, npts=(5, 2))
        bad = self.last
        self.assertEqual(run(good).returncode, 0)
        out = run(unk)
        self.assertEqual(out.returncode, 3, out.stdout)
        self.assertIn("INCOMPLETE", out.stdout)
        self.assertNotIn("PASS", out.stdout)
        self.assertEqual(run(good, unk, bad).returncode, 1)
        self.assertNotEqual(subprocess.run([sys.executable, str(TOOL), "--spec", str(SPEC), "--deep-max-chunks", "1", str(good)],
                                           capture_output=True).returncode, 0)

    # ---- real CLI outputs, mutated in exactly one place
    def mutate_real(self, archive, member, fn):
        """Rewrite one Parquet member of a real archive via fn(chunk struct pylist cols) and repack."""
        out = self.tmp / ("mut-" + archive.name)
        with zipfile.ZipFile(archive) as z:
            idx = json.loads(z.read("mzpeak_index.json"))
            pf = pq.ParquetFile(io.BytesIO(z.read(member)))
            t = pf.read()
            ch = t.column("chunk").combine_chunks()
            cols = {ch.type.field(i).name: ch.field(i).to_pylist() for i in range(ch.type.num_fields)}
            fn(cols)
            st = pa.StructArray.from_arrays([pa.array(cols[f.name], f.type) for f in ch.type], fields=list(ch.type))
            sink = io.BytesIO()
            pq.write_table(pa.table({"chunk": st}).replace_schema_metadata(t.schema.metadata), sink,
                           write_page_index=True, write_statistics=True)
            blob = sink.getvalue()
            for f in idx["files"]:
                if f["name"] == member:
                    f["checksum"] = hashlib.sha512(blob).hexdigest()
            with zipfile.ZipFile(out, "w", zipfile.ZIP_STORED) as w:
                for info in z.infolist():
                    data = blob if info.filename == member else json.dumps(idx).encode() \
                        if info.filename == "mzpeak_index.json" else z.read(info.filename)
                    w.writestr(zipfile.ZipInfo(info.filename), data)
        return out

    @staticmethod
    def shift_one_point(cols):
        """Move one intensity between two chunks of one spectrum: per-entity totals stay equal."""
        idx = cols["spectrum_index"]
        r = next(i for i in range(len(idx) - 1) if idx[i] == idx[i + 1] and len(cols["intensity"][i]) > 1)
        cols["intensity"][r + 1] = cols["intensity"][r + 1] + [cols["intensity"][r][-1]]
        cols["intensity"][r] = cols["intensity"][r][:-1]

    def test_real_delta_archive(self):
        a = cli_archive(self.tmp, "data/small.RAW", "--no-numpress")
        self.assertDeepPass(check_draft6.check_archive(a, self.spec, deep=True))
        m = self.mutate_real(a, "spectra_data.parquet", self.shift_one_point)
        self.assertTrue(check_draft6.check_archive(m, self.spec)["ok"], "control: the shallow gate accepts the shift")
        r = check_draft6.check_archive(m, self.spec, deep=True)
        self.assertDeepFails(r, "deep_parallel_length")
        self.assertEqual(r["counts"]["deep:deep_length"], 2)
        m = self.mutate_real(a, "spectra_peaks.parquet",
                             lambda c: c["mz_chunk_end"].__setitem__(5, c["mz_chunk_end"][5] + 1e-3))
        self.assertDeepFails(check_draft6.check_archive(m, self.spec, deep=True), "deep_end")

    def test_real_numpress_archive(self):
        a = cli_archive(self.tmp, "data/small.RAW")
        r = check_draft6.check_archive(a, self.spec, deep=True)
        if pynumpress is None:
            self.assertIncomplete(r, "numpress_decoder_unavailable")
            return
        self.assertDeepPass(r)
        m = self.mutate_real(a, "spectra_data.parquet", self.shift_one_point)
        self.assertTrue(check_draft6.check_archive(m, self.spec)["ok"])
        self.assertDeepFails(check_draft6.check_archive(m, self.spec, deep=True), "deep_parallel_length")
        m = self.mutate_real(a, "spectra_data.parquet",
                             lambda c: c["mz_chunk_start"].__setitem__(3, c["mz_chunk_start"][3] - 1e-3))
        self.assertDeepFails(check_draft6.check_archive(m, self.spec, deep=True), "deep_start")
        m = self.mutate_real(a, "spectra_peaks.parquet",
                             lambda c: c["mz_chunk_end"].__setitem__(7, c["mz_chunk_end"][7] + 1e-3))
        self.assertDeepFails(check_draft6.check_archive(m, self.spec, deep=True), "deep_end")

    def test_real_point_archive_is_not_applicable(self):
        r = check_draft6.check_archive(cli_archive(self.tmp, "data/small.RAW", "--layout", "point"), self.spec, deep=True)
        self.assertTrue(r["ok"], r["errors"])
        self.assertEqual(r["deep_signal"]["status"], "not_applicable")


if __name__ == "__main__":
    unittest.main()
