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
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / "tools" / "check_draft6.py"
SPEC = Path(os.environ.get("MZPEAK_SPEC", "/tmp/mzpeak-review-spec"))
RUNS = Path(os.environ.get("MZPEAK_RUNS", "/tmp/mzpeak-review-runs"))
sys.path.insert(0, str(TOOL.parent))
import check_draft6  # noqa: E402

U64 = pa.uint64()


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

    def test_duplicate_id_and_dangling_reference(self):
        p = self.tmp / "a.mzpeak"
        idx = build(p, point_members())
        sw = idx["metadata"]["software_list"]
        sw.append(dict(sw[0]))
        idx["metadata"]["data_processing_method_list"] = [{"id": "dp", "methods": [
            {"order": 1, "software_reference": "nope", "parameters": []}]}]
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

    # ---- real converter outputs, when present
    @unittest.skipUnless((RUNS / "truncated.mzpeak").is_file(), "no review runs")
    def test_real_truncated_fails(self):
        self.assertFalse(check_draft6.check_archive(RUNS / "truncated.mzpeak", self.spec)["ok"])

    @unittest.skipUnless((RUNS / "default.mzpeak").is_file(), "no review runs")
    def test_real_default_reports_counts(self):
        r = check_draft6.check_archive(RUNS / "default.mzpeak", self.spec)
        self.assertGreater(r["counts"].get("column_chunks_checked", 0), 0, r)
        self.assertGreater(r["counts"].get("members_hashed", 0), 0, r)


if __name__ == "__main__":
    unittest.main()
