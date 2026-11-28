"""Wire inputs for the independent public mzML comparison."""
import base64
from pathlib import Path
import struct
import tempfile
import unittest

from public_reader_e2e import compare, entities, file_hash, reusable_candidate


def array(role, values, unit="", grouped=False):
    params = ('<referenceableParamGroupRef ref="double"/>'
              if grouped else '<cvParam accession="MS:1000523"/>')
    params += f'<cvParam accession="{role}" {unit}/>'
    raw = base64.b64encode(struct.pack(f"<{len(values)}d", *values)).decode()
    return f"<binaryDataArray>{params}<binary>{raw}</binary></binaryDataArray>"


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
