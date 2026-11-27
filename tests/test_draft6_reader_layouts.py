"""Independent PyArrow rewrites exercising Draft 6 metadata layouts.

Run after cargo build with pyarrow installed, using
python -m unittest discover -s tests -p test_draft6_reader_layouts.py.
"""
import base64
import hashlib
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zipfile
import zlib

import pyarrow as pa
import pyarrow.parquet as pq

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("MZPEAK_CONVERT", ROOT / "target" / "debug" / "mzpeak-convert"))
AUX_VALUES = (3.25, 7.5)


def rewrite_metadata(source, output, nested, opaque=False):
    with zipfile.ZipFile(source) as old, zipfile.ZipFile(output, "w", zipfile.ZIP_STORED) as new:
        index = json.loads(old.read("mzpeak_index.json"))
        for entry in index["files"]:
            name = entry["name"]
            raw = old.read(name)
            kind = entry["data_kind"]
            if name.endswith(".parquet") and kind not in ("data_arrays", "peaks"):
                table = pq.read_table(io.BytesIO(raw))
                if kind == "metadata":
                    labels = pa.array(["Draft 6 label" if i % 2 == 0 else None
                                       for i in range(table.num_rows)], type=pa.string())
                    path = "opt_label"
                    if nested:
                        labels = pa.StructArray.from_arrays(
                            [labels], names=["opt_label"], mask=labels.is_null())
                        table = table.append_column("opt_details", labels)
                        path = "opt_details.opt_label"
                    else:
                        table = table.append_column(path, labels)
                    entry.setdefault("column_mapping", []).append(
                        {"name": "layout test label", "path": path})
                    if entry["entity_type"] == "chromatogram" and table.num_rows > 0:
                        table = add_auxiliary(table, opaque)

                if kind == "precursors" and "activation" in table.column_names:
                    activation = table["activation"].combine_chunks()
                    names = [field.name for field in activation.type if field.name != "parameters"]
                    packed = pa.StructArray.from_arrays(
                        [activation.field(name) for name in names],
                        names=names, mask=activation.is_null())
                    table = table.set_column(table.column_names.index("activation"), "activation", packed)

                output_bytes = io.BytesIO()
                # No embedded Arrow schema hint: strings and lists use 32-bit offsets.
                pq.write_table(table, output_bytes, write_page_index=True, store_schema=False)
                raw = output_bytes.getvalue()
                entry["checksum"] = hashlib.sha512(raw).hexdigest()
            new.writestr(name, raw)
        new.writestr("mzpeak_index.json", json.dumps(index))


def add_auxiliary(table, opaque):
    position = table.column_names.index("auxiliary_arrays")
    dtype = table.schema.field(position).type
    arrays = table.column(position).to_pylist()
    def descriptor(name, accession, data, compression="MS:1000576", dtype="MS:1000523"):
        return {
            "data": list(data), "name": {"name": name, "accession": accession},
            "data_type": dtype, "compression": compression, "items": len(AUX_VALUES),
            "parameters": [], "data_processing_id": None,
        }

    raw_f64 = struct.pack("<2d", *AUX_VALUES)
    arrays[0] = (arrays[0] or []) + [
        descriptor("signal to noise array", "MS:1000517", zlib.compress(raw_f64), "MS:1000574"),
    ]
    if opaque:
        arrays[0].extend([
            descriptor("name-only array", None, raw_f64),
            descriptor("mean charge array", "MS:1002478", struct.pack("<2f", *AUX_VALUES), dtype="MS:1000521"),
            descriptor("new codec array", None, zlib.compress(raw_f64), "MS:1003088"),
            descriptor("opaque half precision array", None, struct.pack("<2e", *AUX_VALUES), dtype="MS:1000520"),
        ])
    table = table.set_column(position, table.schema.field(position), pa.array(arrays, dtype))
    count_position = table.column_names.index("number_of_auxiliary_arrays")
    field = table.schema.field(count_position)
    return table.set_column(count_position, field, pa.array([len(a or []) for a in arrays], field.type))


def read_auxiliary(observation):
    for array in observation.findall(".//{*}binaryDataArray"):
        terms = {p.attrib["accession"] for p in array.findall("{*}cvParam")}
        if "MS:1000517" in terms:
            raw = base64.b64decode(array.find("{*}binary").text)
            if "MS:1000574" in terms:
                raw = zlib.decompress(raw)
            return struct.unpack("<2d", raw)
    raise AssertionError("missing auxiliary signal-to-noise array")


@unittest.skipUnless(BIN.is_file(), f"build the converter first ({BIN})")
class Draft6ReaderLayouts(unittest.TestCase):
    def convert(self, source, output, *args):
        completed = subprocess.run(
            [str(BIN), str(source), "-q", "-o", str(output), *args],
            capture_output=True, text=True, check=False)
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_flat_and_sparse_nested_metadata_survive_mzml_export(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = Path(temp)
            source = temp / "base.mzpeak"
            self.convert(ROOT / "tests/fixtures/pda_uv.pwiz.mzML", source, "--layout", "point")
            documents = []
            for nested in (False, True):
                archive = temp / f"third-party-{nested}.mzpeak"
                output = temp / f"third-party-{nested}.mzML"
                rewrite_metadata(source, archive, nested)
                self.convert(archive, output)
                root = ET.parse(output).getroot()
                entities = root.findall(".//{*}spectrum") + root.findall(".//{*}chromatogram")
                labels = {
                    (entity.tag, entity.attrib["id"]): tuple(
                        p.attrib["value"] for p in entity.findall("{*}userParam")
                        if p.attrib.get("name") == "layout test label")
                    for entity in entities
                }
                wavelength = [s for s in root.findall(".//{*}spectrum") if
                              any(p.attrib.get("accession") == "MS:1000804" for p in s.findall("{*}cvParam"))]
                self.assertTrue(any(labels[(s.tag, s.attrib["id"])] for s in wavelength))
                self.assertIn((), labels.values(), "nullable metadata lost its sparsity")
                chromatogram = root.find(".//{*}chromatogram")
                self.assertEqual(read_auxiliary(chromatogram), AUX_VALUES)
                self.assertTrue(root.findall(".//{*}activation/{*}cvParam"))
                documents.append(labels)
            self.assertEqual(*documents)

    def test_opaque_auxiliary_descriptors_survive_archive_rewrites(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = Path(temp)
            source = temp / "base.mzpeak"
            archive = temp / "third-party.mzpeak"
            output = temp / "third-party.mzML"
            rewritten = temp / "rewritten.mzpeak"
            self.convert(ROOT / "tests/fixtures/pda_uv.pwiz.mzML", source, "--layout", "point")
            rewrite_metadata(source, archive, nested=True, opaque=True)
            self.convert(archive, output)
            chromatogram = ET.parse(output).getroot().find(".//{*}chromatogram")
            self.assertEqual(read_auxiliary(chromatogram), AUX_VALUES)
            named = {p.attrib.get("value") for p in chromatogram.findall(".//{*}cvParam")
                     if p.attrib.get("accession") == "MS:1000786"}
            self.assertTrue({"name-only array", "mean charge array"} <= named)
            self.assertTrue({"new codec array", "opaque half precision array"}.isdisjoint(named))
            self.convert(archive, rewritten, "--rt", "0-999")
            def auxiliary_descriptors(path):
                with zipfile.ZipFile(path) as packed:
                    table = pq.read_table(io.BytesIO(packed.read("chromatograms_metadata.parquet")))
                    return table["auxiliary_arrays"][0].as_py()
            self.assertEqual(auxiliary_descriptors(rewritten), auxiliary_descriptors(archive))


if __name__ == "__main__":
    unittest.main()
