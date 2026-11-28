"""Wire inputs for the independent public mzML comparison."""
import base64
from pathlib import Path
import struct
import tempfile
import unittest
import zlib

from public_reader_e2e import compare, entities, file_hash, reusable_candidate


def array(role, values, unit="", grouped=False, length=""):
    params = ('<referenceableParamGroupRef ref="double"/>'
              if grouped else '<cvParam accession="MS:1000523"/>')
    params += f'<cvParam accession="{role}" {unit}/>'
    raw = base64.b64encode(struct.pack(f"<{len(values)}d", *values)).decode()
    return f"<binaryDataArray {length}>{params}<binary>{raw}</binary></binaryDataArray>"


class PublicPrimary(unittest.TestCase):
    def parse(self, kind, length, arrays):
        groups = ('<referenceableParamGroupList count="1">'
                  '<referenceableParamGroup id="double"><cvParam accession="MS:1000523"/>'
                  '</referenceableParamGroup></referenceableParamGroupList>')
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "input.mzML"
            path.write_text(
                f'<mzML xmlns="http://psi.hupo.org/ms/mzml">{groups}'
                f'<{kind} id="s" defaultArrayLength="{length}">{arrays}</{kind}></mzML>')
            return entities(path)

    def test_equal_positive_declarations_without_signal_fail(self):
        with self.assertRaisesRegex(ValueError, "missing or unsupported primary"):
            self.parse("spectrum", 12, "")
        rows = {("spectrum", "s"): (12, {})}
        with self.assertRaisesRegex(ValueError, "missing or unsupported primary"):
            compare(rows, rows)

    def test_same_wrong_primary_length_fails(self):
        mz = array("MS:1000514", [10, 20])
        intensity = array("MS:1000515", [3, 4])
        with self.assertRaisesRegex(ValueError, "has 2 values; defaultArrayLength is 3"):
            self.parse("spectrum", 3, mz + intensity)

    def test_optical_axis_and_referenced_dtype(self):
        rows = self.parse("spectrum", 2, array("MS:1000617", [200, 300], grouped=True)
                          + array("MS:1000515", [1, 2], grouped=True))
        self.assertEqual(compare(rows, rows)["identical_primary"], 1)

    def test_time_units_and_zero_length_legacy_form(self):
        intensity = array("MS:1000515", [3, 4])
        seconds = self.parse("chromatogram", 2, intensity
                             + array("MS:1000595", [60, 120], 'unitAccession="UO:0000010"'))
        minutes = self.parse("chromatogram", 2, intensity
                             + array("MS:1000595", [1, 2], 'unitAccession="UO:0000031"'))
        self.assertEqual(compare(seconds, minutes)["identical_primary"], 1)
        empty = self.parse("chromatogram", 0, "")
        self.assertEqual(compare(empty, empty)["identical_primary"], 1)


    def test_time_and_telemetry_compare_values_roles_and_units(self):
        time = array("MS:1000595", [1, 2])
        pressure = array("MS:1000821", [10, 20], 'unitAccession="UO:0000110"')
        flow = array("MS:1000820", [10, 20], 'unitAccession="UO:0000271"')
        row = self.parse("chromatogram", 2, time + pressure)
        self.assertEqual(compare(row, row)["identical_primary"], 1)
        for other in (flow, array("MS:1000515", [10, 20]),
                      array("MS:1000821", [10, 20], 'unitAccession="UO:0010052"'),
                      array("MS:1000821", [11, 20], 'unitAccession="UO:0000110"')):
            changed = self.parse("chromatogram", 2, time + other)
            self.assertEqual(compare(row, changed)["identical_primary"], 0)
        mixed = self.parse("chromatogram", 2, time + pressure + flow + array("MS:1000515", [1, 2]))
        self.assertEqual(len(next(iter(mixed.values()))[1]), 4)

    def test_numeric_wire_encodings_fail_closed(self):
        time = array("MS:1000595", [1, 2])
        payload = array("MS:1000821", [10, 20])

        def with_terms(data, *terms):
            tags = "".join(f'<cvParam accession="{term}"/>' for term in terms)
            return data.replace("<binary>", tags + "<binary>")

        for terms in (("MS:1002312",), ("MS:1002748", "MS:1000574"),
                      ("MS:1003782",), ("MS:1002841",), ("IMS:1000104",),
                      ("MS:1000574", "MS:1000576")):
            with self.subTest(terms=terms), self.assertRaisesRegex(ValueError, "binary compression/storage"):
                self.parse("chromatogram", 2, time + with_terms(payload, *terms))
        with self.assertRaisesRegex(ValueError, "binary compression/storage"):
            self.parse("spectrum", 2, array("MS:1000514", [1, 2])
                       + with_terms(array("MS:1000515", [10, 20]), "MS:1003088"))
        raw = struct.pack("<2d", 10, 20)
        compressed = with_terms(payload, "MS:1000574").replace(base64.b64encode(raw).decode(),
                         base64.b64encode(zlib.compress(raw)).decode())
        plain = self.parse("chromatogram", 2, time + with_terms(payload, "MS:1000576"))
        self.assertEqual(compare(plain, self.parse("chromatogram", 2, time + compressed))["identical_primary"], 1)

    def test_ascii_telemetry_keeps_string_boundaries(self):
        time = array("MS:1000595", [1, 2])

        def string_array(text):
            raw = base64.b64encode(text).decode()
            return ('<binaryDataArray><cvParam accession="MS:1001479"/>'
                    '<cvParam accession="MS:1000786" value="Sensor state"/>'
                    f'<binary>{raw}</binary></binaryDataArray>')

        row = self.parse("chromatogram", 2, time + string_array(b"open\0closed\0"))
        different = self.parse("chromatogram", 2, time + string_array(b"open\0locked\0"))
        self.assertEqual(compare(row, row)["identical_primary"], 1)
        self.assertEqual(compare(row, different)["identical_primary"], 0)
        with self.assertRaisesRegex(ValueError, "malformed ASCII"):
            self.parse("chromatogram", 2, time + string_array(b"open\0closed"))

    def test_auxiliary_lengths_and_distinct_named_arrays(self):
        time = array("MS:1000595", [1, 2])
        auxiliary = array("MS:1000786", [7], 'value="Displacement"', length='arrayLength="1"')
        signal = array("MS:1000786", [7, 8], 'value="Displacement"')
        different = array("MS:1000786", [7, 8], 'value="Temperature"')
        mixed = self.parse("chromatogram", 2, time + auxiliary + signal + different)
        self.assertEqual(len(next(iter(mixed.values()))[1]), 3)
        with self.assertRaisesRegex(ValueError, "duplicate primary array"):
            self.parse("chromatogram", 2, time + signal + signal)
        with self.assertRaisesRegex(ValueError, "missing or unsupported primary"):
            self.parse("chromatogram", 2, time + auxiliary)
        with self.assertRaisesRegex(ValueError, "has 1 values; expected 2"):
            self.parse("chromatogram", 2, time + array("MS:1000821", [7]))
        with self.assertRaisesRegex(ValueError, "missing or unsupported primary"):
            self.parse("spectrum", 2, array("MS:1000514", [10, 20]) + signal)



class CandidateReceipt(unittest.TestCase):
    def test_known_source_binary_options_and_bytes_allow_comparison_rerun(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "candidate.mzML"
            output.write_bytes(b"finished candidate export")
            options = ["--force", "--no-chromatograms"]
            before = {"input_sha256": "source", "binary_sha256": "candidate",
                      "harness_sha256": "old harness", "candidate_exit": 0,
                      "candidate_options": options, "candidate_mzml_sha256": file_hash(output)}
            result = {**before, "harness_sha256": "new harness", "openms_sha256": "new oracle"}
            self.assertTrue(reusable_candidate(before, result, output, options, None))
            self.assertFalse(reusable_candidate(before, result, output, ["--force"], None))
            for key in ("input_sha256", "binary_sha256"):
                self.assertFalse(reusable_candidate(before, {**result, key: "changed"}, output,
                                                    options, None))
            del before["candidate_options"]
            self.assertFalse(reusable_candidate(before, result, output, options, None))
            self.assertTrue(reusable_candidate(before, result, output, options, "old harness"))
            output.write_bytes(b"changed candidate export")
            self.assertFalse(reusable_candidate(before, result, output, options, "old harness"))
