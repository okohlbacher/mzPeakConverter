#!/usr/bin/env python3
"""Replay out-of-tree examples. Requires NumPy and PyArrow; scratch must have space for two exports."""

import argparse
import csv
import hashlib
import io
import shutil
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zipfile
from collections import Counter
from itertools import zip_longest
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
from compare_lcd_native_mzml import NS, MZ_ARRAY, INTENSITY_ARRAY, decode_binary, find_rotation

WAVELENGTH_ARRAY = "MS:1000617"
TIME_ARRAY = "MS:1000595"
ABSORBANCE_UNIT = "UO:0000269"


def spectra(path):
    """Read one spectrum at a time, excluding the XML index and auxiliary arrays."""
    stack = []
    with path.open("rb") as stream:
        for event, element in ET.iterparse(stream, events=("start", "end")):
            if event == "start":
                stack.append(element)
                continue
            stack.pop()
            if element.tag != NS + "spectrum":
                continue
            arrays = {}
            for binary in element.iter(NS + "binaryDataArray"):
                accession, array = decode_binary(binary)
                if not accession and any(child.get("accession") == WAVELENGTH_ARRAY for child in binary):
                    accession = WAVELENGTH_ARRAY
                if accession in (MZ_ARRAY, INTENSITY_ARRAY, WAVELENGTH_ARRAY):
                    arrays[accession] = array
            yield element.attrib["id"], arrays
            # ElementTree otherwise retains each empty spectrum element.
            stack[-1].remove(element)


def chromatograms(path):
    """Read the time and signal arrays of the small UV example."""
    for chrom in ET.parse(path).iter(NS + "chromatogram"):
        arrays = {}
        for binary in chrom.iter(NS + "binaryDataArray"):
            for cv in binary.findall(NS + "cvParam"):
                accession = cv.get("accession")
                if accession == TIME_ARRAY:
                    arrays["time"] = (cv.get("unitAccession"), decode_binary(binary)[1])
                elif accession == INTENSITY_ARRAY or cv.get("unitAccession") == ABSORBANCE_UNIT:
                    arrays["intensity"] = (cv.get("unitAccession"), decode_binary(binary)[1])
        yield chrom.attrib["id"], arrays


def compare(expected, actual, mz_atol, match_ids=True):
    """Count each type of scientific difference without retaining the decoded run."""
    counts = Counter()
    for left, right in zip_longest(spectra(expected), spectra(actual)):
        if left is None or right is None:
            counts["extra_or_missing_spectra"] += 1
            continue
        (source_id, source), (export_id, export) = left, right
        counts["paired_spectra"] += 1
        if match_ids and source_id != export_id:
            counts["id_mismatch"] += 1
        if set(source) != set(export):
            counts["array_presence_mismatch"] += 1
            continue
        for kind, label, tol in ((MZ_ARRAY, "mz", mz_atol), (INTENSITY_ARRAY, "intensity", 0),
                                 (WAVELENGTH_ARRAY, "wavelength", 0)):
            if kind not in source:
                continue
            a, b = source[kind], export[kind]
            n = min(a.size, b.size)
            if kind == MZ_ARRAY and n:
                finite = np.isfinite(a[:n]) & np.isfinite(b[:n])
                if finite.any():
                    residual = np.max(np.abs(a[:n][finite] - b[:n][finite]))
                    counts["max_abs_mz_prefix_error"] = max(counts["max_abs_mz_prefix_error"], float(residual))
            if a.shape != b.shape:
                counts[label + "_length_mismatch"] += 1
                if b.size + 1 == a.size:
                    counts[label + "_one_value_short"] += 1
            else:
                counts[label + "_points"] += a.size
                ok = np.array_equal(a, b, equal_nan=True) if tol == 0 else np.allclose(a, b, rtol=0, atol=tol, equal_nan=True)
                if ok:
                    continue
                counts[label + "_value_mismatch"] += 1
            if kind == INTENSITY_ARRAY and n >= 16:
                shift = find_rotation(b, a)
                if shift is not None:
                    counts["rotated_intensities"] += 1
                    counts[f"rotation_shift_{shift}"] += 1
    return counts


def require_equal(counts, name):
    print(name, dict(counts), flush=True)
    if not counts["paired_spectra"] or not counts["mz_points"]:
        raise ValueError(f"{name}: compared no MS spectra or m/z points")
    if any(value for name, value in counts.items() if name.endswith("mismatch") or name == "extra_or_missing_spectra"):
        raise ValueError(f"{name}: spectrum mismatch")


def run(converter, source, output, *flags, expected_error=None):
    result = subprocess.run([str(converter), str(source), "-o", str(output), "-q", *flags],
                            capture_output=True, text=True)
    if expected_error is not None:
        if not result.returncode or expected_error not in result.stderr or output.exists():
            raise ValueError(f"{source.name}: expected {expected_error!r}, exit {result.returncode}: {result.stderr}")
    elif result.returncode or not output.is_file():
        raise ValueError(f"{source.name}: exit {result.returncode}: {result.stderr}")


def legacy_archive(path, converter, scratch, wavelength, imaging_source, wavelength_source):
    """Independently inspect the packed layout, then verify the CLI refuses it cleanly."""
    import pyarrow.parquet as pq

    def column(archive, member, parent, field):
        table = pq.ParquetFile(io.BytesIO(archive.read(member + ".parquet"))).read(columns=[parent + "." + field])
        return [item[parent][field] for item in table.to_pylist()]

    with zipfile.ZipFile(path) as archive:
        ids = column(archive, "spectra_metadata", "spectrum", "id")
        point_facet = "spectra_peaks" if wavelength else "spectra_data"
        points = column(archive, point_facet, "point", "spectrum_index")
        assert set(points) == set(range(len(ids))), path
        if wavelength:
            assert (len(ids), ids[0], ids[-1], len(points)) == (212, "scanId=639", "scanId=209679", 24310)
            uv_ids = column(archive, "wavelength_spectra_metadata", "spectrum", "id")
            uv_points = column(archive, "wavelength_spectra_data", "point", "wavelength_spectrum_index")
            assert (len(uv_ids), uv_ids[0], uv_ids[-1], len(uv_points)) == (520, "merged=212 row=0", "merged=731 row=519", 49920)
            assert Counter(uv_points) == {i: 96 for i in range(len(uv_ids))}
            wave = np.asarray(column(archive, "wavelength_spectra_data", "point", "wavelength")).reshape(-1, 96)
            signal = np.asarray(column(archive, "wavelength_spectra_data", "point", "intensity")).reshape(-1, 96)
            assert np.all(np.diff(wave, axis=1) > 0) and np.isfinite(signal).all()
            traces = column(archive, "chromatograms_metadata", "chromatogram", "id")
            assert traces == ["TIC", "DAD1 A: Sig=272,16 Ref=360,100"]
            if wavelength_source:
                converted = scratch / "wavelength.mzpeak"
                exported = scratch / "wavelength.mzML"
                run(converter, wavelength_source, converted, "--lossless")
                run(converter, converted, exported, "--to", "mzml")
                source = dict(spectra(wavelength_source))
                expected = dict(spectra(exported))
                # The export merges the two facet families by time. Native IDs identify spectra.
                assert set(source) == set(expected) == set(ids) | set(uv_ids)
                for sid, arrays in source.items():
                    assert arrays.keys() == expected[sid].keys(), sid
                    for kind, data in arrays.items():
                        np.testing.assert_array_equal(data, expected[sid][kind], err_msg=f"{sid} {kind}")
                old_mz = np.asarray(column(archive, point_facet, "point", "mz"))
                old_intensity = np.asarray(column(archive, point_facet, "point", "intensity"))
                old_index = np.asarray(points)
                for i, sid in enumerate(ids):
                    np.testing.assert_array_equal(old_mz[old_index == i], expected[sid][MZ_ARRAY])
                    np.testing.assert_array_equal(old_intensity[old_index == i], expected[sid][INTENSITY_ARRAY].astype(np.float32))
                for i, sid in enumerate(uv_ids):
                    np.testing.assert_array_equal(wave[i], expected[sid][WAVELENGTH_ARRAY].astype(np.float32))
                    np.testing.assert_array_equal(signal[i], expected[sid][INTENSITY_ARRAY].astype(np.float32))
                original_traces = dict(chromatograms(wavelength_source))
                modern_traces = dict(chromatograms(exported))
                assert set(original_traces) == set(traces)
                assert set(modern_traces) == {*traces, "BPC"}, "retain source traces and synthesize only BPC"
                trace_index = np.asarray(column(archive, "chromatograms_data", "point", "chromatogram_index"))
                assert Counter(trace_index) == {0: 212, 1: 526}
                for i, sid in enumerate(traces):
                    for kind, (unit, values) in original_traces[sid].items():
                        actual_unit, actual = modern_traces[sid][kind]
                        assert actual_unit == unit
                        np.testing.assert_array_equal(actual, values)
                        field = "intensity_f32_au" if kind == "intensity" and unit == ABSORBANCE_UNIT else kind
                        stored = np.asarray(column(archive, "chromatograms_data", "point", field))[trace_index == i]
                        np.testing.assert_array_equal(stored, values)
                print(f"OK {path.name} packed MS and DAD pairs and both source traces match the replay")
        else:
            assert ids == [f"Scan={i}" for i in range(1, 10)]
            assert len(points) == 36856
            positions = [column(archive, "spectra_metadata", "scan", key)
                         for key in ("IMS_1000050_position_x", "IMS_1000051_position_y")]
            assert set(zip(*positions)) == {(x, y) for x in range(1, 4) for y in range(1, 4)}
            if imaging_source:
                converted = scratch / "processed.mzpeak"
                direct = scratch / "direct.mzML"
                exported = scratch / "processed.mzML"
                run(converter, imaging_source, direct, "--to", "mzml")
                run(converter, imaging_source, converted, "--lossless")
                run(converter, converted, exported, "--to", "mzml")
                require_equal(compare(direct, exported, mz_atol=0), imaging_source.name)
                mz = np.asarray(column(archive, point_facet, "point", "mz"))
                intensity = np.asarray([v or 0.0 for v in column(archive, point_facet, "point", "intensity")])
                older_nonzero = 0
                for i, (sid, arrays) in enumerate(spectra(exported)):
                    assert sid == ids[i], (sid, ids[i])
                    older = (np.asarray(points) == i) & (intensity != 0)
                    kept = arrays[INTENSITY_ARRAY] != 0
                    np.testing.assert_array_equal(mz[older], arrays[MZ_ARRAY][kept])
                    np.testing.assert_array_equal(intensity[older], arrays[INTENSITY_ARRAY][kept])
                    older_nonzero += older.sum()
                assert older_nonzero == 23370
                print(f"OK {path.name} {older_nonzero} nonzero data pairs agree exactly with the source replay")
    run(converter, path, scratch / "legacy.mzML", "--to", "mzml", expected_error="pre-0.7.0 packed metadata layout")
    print(f"OK {path.name} primary rows and native IDs, packed-layout refusal")


def replay(case, path, converter, scratch, imaging_source, wavelength_source, native):
    archive = scratch / "converted.mzpeak"
    export = scratch / "export.mzML"
    if case in {"legacy-imaging-archive", "wavelength-archive"}:
        legacy_archive(path, converter, scratch, wavelength=case == "wavelength-archive",
                       imaging_source=imaging_source, wavelength_source=wavelength_source)
        return
    if case == "vendor-lcd":
        if not native:
            print(f"SKIP {path.name} native .lcd conversion needs the Windows Shimadzu reader")
            return
        local = scratch / path.name
        shutil.copy2(path, local)
        run(converter, local, archive, "--no-vendor")
        run(converter, archive, export, "--to", "mzml")
        require_equal(compare(path.with_suffix(".mzML"), export, mz_atol=1e-6, match_ids=False), path.name)
        return
    if case == "source-mzml":
        run(converter, path, archive, "--lossless")
        run(converter, archive, export, "--to", "mzml")
        require_equal(compare(path, export, mz_atol=0), path.name)
        return
    run(converter, path, export, "--to", "mzml")
    basename = path.name.split(".native")[0].split(".from-mzml")[0]
    oracle = path.with_name(basename + ".mzML")
    if oracle.is_file():
        counts = compare(oracle, export, mz_atol=1e-6, match_ids=".from-mzml." in path.name)
        if case == "historical-archive":
            print(path.name, "stale-library negative oracle", dict(counts), flush=True)
            if not counts["rotated_intensities"] or not counts["intensity_one_value_short"]:
                raise ValueError(f"{path.name}: expected captured intensity rotation and clipping")
            residual = counts["max_abs_mz_prefix_error"]
            if ".pre-fix-0.9.0." in path.name:
                if not 1e-6 < residual <= 5.1e-5:
                    raise ValueError(f"{path.name}: unexpected coarse m/z residual {residual:.3g} Da")
            elif not residual <= 1e-6:
                raise ValueError(f"{path.name}: unexpected MassHigh m/z residual {residual:.3g} Da")
        else:
            require_equal(counts, path.name)
    else:
        # Blind and HEK have only archive pairs in this checkout.
        counterpart = path.with_name(basename + ".native" + (".pre-iomodule5" if case == "archive" else "") + ".mzpeak")
        baseline = scratch / "baseline.mzML"
        run(converter, counterpart, baseline, "--to", "mzml")
        counts = compare(baseline, export, mz_atol=1e-6, match_ids=False)
        require_equal(counts, path.name + " native archive-pair comparison")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("converter", type=lambda p: Path(p).resolve())
    parser.add_argument("source_checkout", type=Path)
    parser.add_argument("scratch", type=Path)
    parser.add_argument("--case", action="append", help="manifest case to run; repeatable")
    parser.add_argument("--match", help="limit to manifest paths containing this text")
    parser.add_argument("--verify-hashes", action="store_true")
    parser.add_argument("--native", action="store_true", help="exercise .lcd conversion on Windows with Shimadzu support")
    parser.add_argument("--imaging-source", type=Path, help="Example_Processed.imzML with its colocated .ibd")
    parser.add_argument("--wavelength-source", type=Path, help="original ProteoWizard Agilent TOF + DAD mzML")
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    n = 0
    failures = []
    with (ROOT / "tests/corpora/local-examples.tsv").open() as manifest:
        for row in csv.DictReader(manifest, delimiter="\t"):
            case, relative = row["case"], row["path"]
            if (args.case and case not in args.case) or (args.match and args.match not in relative):
                continue
            n += 1
            path = args.source_checkout / relative
            try:
                if path.stat().st_size != int(row["bytes"]):
                    raise ValueError("manifest size mismatch")
                if args.verify_hashes:
                    with path.open("rb") as stream:
                        if hashlib.file_digest(stream, "sha256").hexdigest() != row["sha256"]:
                            raise ValueError("manifest SHA-256 mismatch")
                with tempfile.TemporaryDirectory(dir=args.scratch) as tmp:
                    replay(case, path, args.converter, Path(tmp), args.imaging_source, args.wavelength_source, args.native)
            except (OSError, ValueError, AssertionError, ET.ParseError) as error:
                failures.append(path.name)
                print(f"FAIL {path.name}: {error}", file=sys.stderr, flush=True)
    if not n:
        parser.error("no matching manifest rows")
    print(f"{n} manifest entries processed, {len(failures)} failures", flush=True)
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
