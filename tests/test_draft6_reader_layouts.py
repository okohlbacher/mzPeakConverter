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
            descriptor("ASCII auxiliary array", None, b"sample\0tag\0", dtype="MS:1001479"),
        ])
    table = table.set_column(position, table.schema.field(position), pa.array(arrays, dtype))
    count_position = table.column_names.index("number_of_auxiliary_arrays")
    field = table.schema.field(count_position)
    return table.set_column(count_position, field, pa.array([len(a or []) for a in arrays], field.type))


def annotated_signal(source, output, layout, wide, numeric_only=False):
    name = "spectra_peaks.parquet"
    string = pa.large_string() if wide else pa.string()
    with zipfile.ZipFile(source) as old, zipfile.ZipFile(output, "w", zipfile.ZIP_STORED) as new:
        index = json.loads(old.read("mzpeak_index.json"))
        for entry in index["files"]:
            raw = old.read(entry["name"])
            if entry["name"] == name:
                parquet = pq.ParquetFile(io.BytesIO(raw))
                table = parquet.read()
                root = table[layout].combine_chunks()
                counts = [1] * len(root)
                if layout == "chunk":
                    counts = [len(row) for row in root.field("intensity").to_pylist()]
                fields = [field.name for field in root.type]
                arrays = [root.field(field) for field in fields]
                if numeric_only:
                    # Remove the existing wide-intensity trigger so the test exercises an
                    # ordinary typed centroid with one regular, indexed supplementary array.
                    intensity_type = pa.float32() if layout == "point" else pa.large_list(pa.float32())
                    position = fields.index("intensity")
                    arrays[position] = arrays[position].cast(intensity_type)
                    columns = [("signal_to_noise", "signal to noise array", "MS:1000517",
                                "MS:1000523", pa.float64(), 3.25)]
                else:
                    columns = [
                        ("opt_ascii", "ASCII annotation", "MS:1000786", "MS:1001479", string, "alpha"),
                        ("opt_unicode", "Unicode annotation", "MS:1000786", "MS:1001479", string, "café"),
                        ("opt_new_dtype", "Future annotation", "MS:1000786", "MS:1000520", string, "unfamiliar"),
                    ]
                footer = {k: v for k, v in parquet.metadata.metadata.items() if k != b"ARROW:schema"}
                array_index = json.loads(footer[b"spectrum_array_index"])
                if numeric_only:
                    for descriptor in array_index["entries"]:
                        if descriptor["array_type"] == "MS:1000515":
                            descriptor["data_type"] = "MS:1000521"
                for field, label, accession, dtype, scalar_type, value in columns:
                    fields.append(field)
                    if layout == "point":
                        values = [value + i if numeric_only else value for i in range(len(root))]
                        arrays.append(pa.array(values, type=scalar_type))
                    else:
                        list_type = pa.large_list(scalar_type) if wide else pa.list_(scalar_type)
                        values = []
                        offset = 0
                        for n in counts:
                            values.append([value + offset + j if numeric_only else value
                                           for j in range(n)])
                            offset += n
                        arrays.append(pa.array(values, type=list_type))
                    array_index["entries"].append({
                        "context": "spectrum", "path": f"{layout}.{field}",
                        "array_name": label, "array_type": accession, "data_type": dtype,
                        "buffer_format": "point" if layout == "point" else "chunk_secondary",
                        "unit": None, "sorting_rank": None,
                    })
                footer[b"spectrum_array_index"] = json.dumps(array_index).encode()
                projected = pa.table({layout: pa.StructArray.from_arrays(arrays, names=fields)})
                encoded = io.BytesIO()
                pq.write_table(projected.replace_schema_metadata(footer), encoded, write_page_index=True)
                raw = encoded.getvalue()
                entry["checksum"] = hashlib.sha512(raw).hexdigest()
            new.writestr(entry["name"], raw)
        new.writestr("mzpeak_index.json", json.dumps(index))


def read_binary(array):
    terms = {p.attrib["accession"] for p in array.findall("{*}cvParam")}
    raw = base64.b64decode(array.find("{*}binary").text)
    if "MS:1000574" in terms:
        raw = zlib.decompress(raw)
    return raw, terms


def read_auxiliary(observation):
    for array in observation.findall(".//{*}binaryDataArray"):
        terms = {p.attrib["accession"] for p in array.findall("{*}cvParam")}
        if "MS:1000517" in terms:
            raw, _ = read_binary(array)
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
            ascii_array = next(array for array in chromatogram.findall(".//{*}binaryDataArray")
                               if any(p.attrib.get("value") == "ASCII auxiliary array"
                                      for p in array.findall("{*}cvParam")))
            payload, terms = read_binary(ascii_array)
            self.assertIn("MS:1001479", terms)
            self.assertEqual(payload, b"sample\0tag\0")
            self.assertEqual(ascii_array.attrib.get("arrayLength", chromatogram.attrib["defaultArrayLength"]), "2")
            self.convert(archive, rewritten, "--rt", "0-999")
            def auxiliary_descriptors(path):
                with zipfile.ZipFile(path) as packed:
                    table = pq.read_table(io.BytesIO(packed.read("chromatograms_metadata.parquet")))
                    return table["auxiliary_arrays"][0].as_py()
            self.assertEqual(auxiliary_descriptors(rewritten), auxiliary_descriptors(archive))

    def test_indexed_numeric_centroid_array_exports_from_both_signal_layouts(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = Path(temp)
            fixture = ROOT / "tests/fixtures/tiny_centroid_only.mzML"
            for layout, mode in (("point", "point"), ("chunk", "chunked")):
                with self.subTest(layout=layout):
                    source = temp / f"{layout}.mzpeak"
                    archive = temp / f"{layout}-foreign.mzpeak"
                    output = temp / f"{layout}.mzML"
                    self.convert(fixture, source, "--layout", mode, "--no-numpress", "--no-mz-lattice")
                    annotated_signal(source, archive, layout, wide=True, numeric_only=True)
                    self.convert(archive, output)
                    spectrum = ET.parse(output).getroot().find(".//{*}spectrum")
                    n = int(spectrum.attrib["defaultArrayLength"])
                    self.assertGreater(n, 0)
                    auxiliaries = [array for array in spectrum.findall(".//{*}binaryDataArray")
                                   if any(p.attrib.get("accession") == "MS:1000517"
                                          for p in array.findall("{*}cvParam"))]
                    self.assertEqual(len(auxiliaries), 1)
                    payload, terms = read_binary(auxiliaries[0])
                    self.assertIn("MS:1000523", terms)
                    self.assertEqual(struct.unpack(f"<{n}d", payload),
                                     tuple(3.25 + i for i in range(n)))

    def test_parallel_ascii_strings_export_from_both_signal_layouts(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = Path(temp)
            fixture = ROOT / "tests/fixtures/tiny_centroid_only.mzML"
            for layout, mode in (("point", "point"), ("chunk", "chunked")):
                source = temp / f"{layout}.mzpeak"
                self.convert(fixture, source, "--layout", mode, "--no-numpress", "--no-mz-lattice")
                for wide in (False, True):
                    archive = temp / f"{layout}-{wide}.mzpeak"
                    output = temp / f"{layout}-{wide}.mzML"
                    annotated_signal(source, archive, layout, wide)
                    self.convert(archive, output)
                    spectrum = ET.parse(output).getroot().find(".//{*}spectrum")
                    arrays = {
                        p.attrib["value"]: array
                        for array in spectrum.findall(".//{*}binaryDataArray")
                        for p in array.findall("{*}cvParam")
                        if p.attrib["accession"] == "MS:1000786"
                    }
                    payload, terms = read_binary(arrays["ASCII annotation"])
                    self.assertIn("MS:1001479", terms)
                    self.assertEqual(payload, b"alpha\0" * int(spectrum.attrib["defaultArrayLength"]))
                    self.assertNotIn("Unicode annotation", arrays)
                    self.assertNotIn("Future annotation", arrays)

                    rewritten = temp / f"{layout}-{wide}-rewritten.mzpeak"
                    self.convert(archive, rewritten, "--rt", "0-999")
                    def labels(path):
                        with zipfile.ZipFile(path) as packed:
                            parquet = pq.ParquetFile(io.BytesIO(packed.read("spectra_peaks.parquet")))
                            root = parquet.read()[layout].combine_chunks()
                            footer = json.loads(parquet.metadata.metadata[b"spectrum_array_index"])
                            entries = [entry for entry in footer["entries"] if ".opt_" in entry["path"]]
                            values = tuple(root.field(field).to_pylist() for field in
                                           ("opt_ascii", "opt_unicode", "opt_new_dtype"))
                            return entries, values
                    self.assertEqual(labels(archive), labels(rewritten))


if __name__ == "__main__":
    unittest.main()
