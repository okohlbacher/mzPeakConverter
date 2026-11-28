"""Check the processing record that an independent reader sees after lossy mzML conversion."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zipfile

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("MZPEAK_CONVERT", ROOT / "target/debug/mzpeak-convert")).resolve()


def archive_metadata(path):
    with zipfile.ZipFile(path) as archive:
        return json.loads(archive.read("mzpeak_index.json"))["metadata"]


def processing_steps(metadata):
    for pipeline in metadata["data_processing_method_list"]:
        for method in pipeline["methods"]:
            yield from method["parameters"]


class IntensityProvenance(unittest.TestCase):
    def test_intensity_rounding_remains_in_processing_history_through_mzml(self):
        source = ROOT / "tests/data/mixed_precision.mzML"
        marker = "intensity-rel:0.001"
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            archive, exported, reimported = (work / n for n in ("first.mzpeak", "export.mzML", "again.mzpeak"))
            for command in ((source, "-o", archive, "--intensity-rel-error", "0.001"),
                            (archive, "-o", exported), (exported, "-o", reimported)):
                subprocess.run([BIN, *command], capture_output=True, check=True)
            metadata = archive_metadata(archive)
            self.assertIn(marker, metadata["transformations"])
            fidelity = metadata["fidelity"]
            self.assertFalse(any(error["encoding"] == marker for error in fidelity["mz_error"]))
            [intensity] = [error for error in fidelity["intensity_error"] if error["encoding"] == marker]
            self.assertEqual(intensity["mantissa_bits"], 9)
            self.assertEqual(intensity["max_rel_error"], 2 ** -10)
            for projection in (metadata, archive_metadata(reimported)):
                self.assertTrue(any(p["name"] == "transformation" and p["value"] == marker
                                    for p in processing_steps(projection)))
            history = ET.parse(exported).findall(".//{*}dataProcessing/{*}processingMethod/{*}userParam")
            self.assertTrue(any(p.get("name") == "transformation" and p.get("value") == marker
                                for p in history))
