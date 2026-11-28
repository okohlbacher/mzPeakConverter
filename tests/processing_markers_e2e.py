"""Verify that literal mzML user parameters and genuine historical processing references coexist."""
import argparse
import hashlib
import json
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory
from xml.etree import ElementTree as ET

FIXTURE = Path("tests/fixtures/tiny.pwiz.1.1.mzML")
LEGACY_ENTITY = "mzPeak entity processing id"
INTERNAL_ENTITY = "mzPeak internal entity processing id"
LEGACY_ARRAY = "mzML array processing overrides"
MARKERS = (LEGACY_ENTITY, INTERNAL_ENTITY, LEGACY_ARRAY)
PRIMARY_ROLES = {"MS:1000514", "MS:1000515", "MS:1000595"}
SOURCE_DEFAULT = "pwiz_processing"
ALTERNATE = "CompassXtract_x0020_processing"


def sha(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def checked_binary(binary, manifest):
    actual = sha(binary)
    if actual != manifest.read_text().split()[0]:
        raise ValueError(f"Binary {binary} differed from {manifest}")
    return actual


def seed(fixture, output, historical):
    document = ET.parse(fixture).getroot()
    if document.tag.endswith("indexedmzML"):
        document = document.find("{*}mzML")
    ns = document.tag.split("}")[0] + "}"
    ET.register_namespace("", ns[1:-1])

    def param(node, name, value):
        idx = next((i for i, child in enumerate(node)
                    if child.tag not in {ns + k for k in ("cvParam", "userParam", "referenceableParamGroupRef")}), len(node))
        node.insert(idx, ET.Element(ns + "userParam", {"name": name, "value": value, "type": "xsd:string"}))

    spectra = document.findall(".//{*}spectrum")
    if historical:
        spectra[0].set("dataProcessingRef", ALTERNATE)
        arrays = spectra[0].findall(".//{*}binaryDataArray")
        arrays[0].set("dataProcessingRef", SOURCE_DEFAULT)
        arrays[1].attrib.pop("dataProcessingRef", None)
    else:
        if any(s.get("id") == "mzpeak-convert" for s in document.findall(".//{*}software")):
            raise ValueError("Vanilla witness already declares the converter")
        for i, (name, value) in enumerate((
            (LEGACY_ENTITY, ALTERNATE),
            (INTERNAL_ENTITY, ALTERNATE),
            (LEGACY_ARRAY, json.dumps([["MZArray", ALTERNATE]])),
            (LEGACY_ARRAY, "[]"),
        )):
            param(spectra[i], name, value)
        # Test ordinary literals beside both a standard entity override and its array override.
        chrom_list = document.find(".//{*}chromatogramList")
        chrom_list.set("defaultDataProcessingRef", ALTERNATE)
        target = chrom_list.find("{*}chromatogram[@id='tic']")
        target.set("dataProcessingRef", SOURCE_DEFAULT)
        for name in (LEGACY_ENTITY, INTERNAL_ENTITY):
            param(target, name, ALTERNATE)
        param(target, LEGACY_ARRAY, json.dumps([["IntensityArray", ALTERNATE]]))
        intensity = next(a for a in target.findall(".//{*}binaryDataArray")
                         if a.find("{*}cvParam[@accession='MS:1000515']") is not None)
        intensity.set("dataProcessingRef", SOURCE_DEFAULT)

    ET.ElementTree(document).write(output, encoding="utf-8", xml_declaration=True)


def snapshot(path, selected):
    root = ET.parse(path)
    processing_version = {entry.get("id"): entry.get("version")
                          for entry in root.findall(".//{*}software")}
    pipelines = {}
    for entry in root.findall(".//{*}dataProcessing"):
        # Ignore conversion/filter software added by this tool. The source methods and their
        # order must survive unchanged under each effective IDREF scope.
        stages = [[step.get("softwareRef"), [p.get("accession") for p in step.findall("{*}cvParam")]]
                  for step in entry.findall("{*}processingMethod")
                  if not step.get("softwareRef", "").startswith("mzpeak-convert")]
        pipelines[entry.get("id")] = stages
    results = {}
    for kind in ("spectrum", "chromatogram"):
        parent = root.find(".//{*}" + kind + "List")
        for item in parent.findall("{*}" + kind):
            identifier = item.get("id")
            if identifier not in selected:
                continue
            default = parent.get("defaultDataProcessingRef")
            entity = item.get("dataProcessingRef", default)
            if entity not in pipelines:
                raise ValueError((path, identifier, entity))
            arrays = {}
            for array in item.findall(".//{*}binaryDataArray"):
                role = [term.get("accession") for term in array.findall("{*}cvParam")
                        if term.get("accession") in PRIMARY_ROLES]
                if not role:
                    continue
                (role,) = role
                if role in arrays:
                    raise ValueError((path, identifier, role))
                arrays[role] = pipelines[array.get("dataProcessingRef", entity)]
            params = sorted([p.get("name"), p.get("value")] for p in item.findall("{*}userParam")
                            if p.get("name") in MARKERS)
            results[identifier] = {"entity_history": pipelines[entity], "array_history": arrays,
                                   "literal_parameters": params}
    if sorted(results) != sorted(selected):
        raise ValueError((path, list(results), selected))
    return results, processing_version


def convert(binary, source, destination):
    process = run([binary, source, "-o", destination], capture_output=True, text=True)
    if process.returncode:
        raise RuntimeError((binary, source, destination, process.stderr))
    return destination


def main():
    args = argparse.ArgumentParser(description=__doc__)
    for key in ("binary", "binary-manifest", "legacy-binary", "legacy-binary-manifest",
                "source-root", "source-manifest", "output"):
        args.add_argument("--" + key, type=Path, required=True)
    args.add_argument("--commit", required=True)
    args.add_argument("--legacy-commit", required=True)
    a = args.parse_args()

    manifest = json.loads(a.source_manifest.read_text())
    fixture = a.source_root / FIXTURE
    if manifest["commit"] != a.commit or sha(fixture) != manifest["files"][str(FIXTURE)]:
        raise ValueError("Fixture/source manifest did not match the requested frozen source")
    candidate_sha = checked_binary(a.binary, a.binary_manifest)
    legacy_sha = checked_binary(a.legacy_binary, a.legacy_binary_manifest)
    receipt = {
        "source_commit": a.commit, "source_manifest_sha256": sha(a.source_manifest),
        "fixture_sha256": sha(fixture), "binary_sha256": candidate_sha,
        "binary_manifest_sha256": sha(a.binary_manifest), "legacy_source_commit": a.legacy_commit,
        "legacy_binary_sha256": legacy_sha, "legacy_binary_manifest_sha256": sha(a.legacy_binary_manifest),
        "legacy_binary_version": run([a.legacy_binary, "--version"], capture_output=True, text=True, check=True).stdout.strip(),
        "harness_sha256": sha(Path(__file__)), "cases": {},
    }
    if "0.19.0-rc.10" not in receipt["legacy_binary_version"]:
        raise ValueError(receipt["legacy_binary_version"])

    with TemporaryDirectory(prefix="mzpc-processing-markers-") as name:
        d = Path(name)
        vanilla = d / "vanilla.mzML"
        seed(fixture, vanilla, historical=False)
        selected = ("scan=19", "scan=20", "scan=21", "sample=1 period=1 cycle=22 experiment=1", "tic")
        expected, _ = snapshot(vanilla, selected)
        if sum(len(entry["literal_parameters"]) for entry in expected.values()) != 7:
            raise ValueError(expected)

        past = d / "legacy-seed.mzML"
        seed(fixture, past, historical=True)
        past_archive = convert(a.legacy_binary, past, d / "legacy.mzpeak")
        past_xml = convert(a.legacy_binary, past_archive, d / "legacy.mzML")
        old_expected, _ = snapshot(past, ("scan=19",))
        witness, versions = snapshot(past_xml, ("scan=19",))
        old_params = dict(witness["scan=19"]["literal_parameters"])
        if (old_params.get(LEGACY_ENTITY) != ALTERNATE
                or json.loads(old_params.get(LEGACY_ARRAY, "null")) != [["MZArray", SOURCE_DEFAULT]]
                or versions.get("mzpeak-convert") != "0.19.0-rc.10"):
            raise ValueError(f"Previous released writer did not generate the historical witness: {old_params}, {versions}")
        if witness["scan=19"]["entity_history"] == old_expected["scan=19"]["entity_history"]:
            raise ValueError("Historical witness already carried equivalent standard entity processing")
        receipt["authentic_legacy_mzml_sha256"] = sha(past_xml)
        receipt["authentic_legacy_archive_sha256"] = sha(past_archive)
        receipt["authentic_legacy_parameters"] = old_params

        for label, source, selected, expected in (
            ("vanilla", vanilla, selected, expected),
            ("genuine-historical", past_xml, ("scan=19",), old_expected),
        ):
            archive = convert(a.binary, source, d / (label + "-archive.mzpeak"))
            rewrite = convert(a.binary, archive, d / (label + "-rewrite.mzpeak"))
            results = {}
            for route, origin in (("direct", source), ("archive", archive), ("rewritten-archive", rewrite)):
                converted = convert(a.binary, origin, d / f"{label}-{route}.mzML")
                actual, _ = snapshot(converted, selected)
                results[route] = {"actual": actual, "mzml_sha256": sha(converted), "passed": actual == expected}
            receipt["cases"][label] = {"input_sha256": sha(source), "expected": expected, "routes": results}

        # A historical archive already carried the old extension. Exercise direct use without
        # routing it through the historical mzML serialization first.
        converted = convert(a.binary, past_archive, d / "legacy-archive-export.mzML")
        actual, _ = snapshot(converted, ("scan=19",))
        receipt["direct_legacy_archive"] = {"actual": actual, "expected": old_expected,
                                            "mzml_sha256": sha(converted), "passed": actual == old_expected}

    checked_binary(a.binary, a.binary_manifest)
    checked_binary(a.legacy_binary, a.legacy_binary_manifest)
    receipt["passed"] = receipt["direct_legacy_archive"]["passed"] and all(
        route["passed"] for case in receipt["cases"].values() for route in case["routes"].values())
    tmp = a.output.with_suffix(".tmp")
    tmp.write_text(json.dumps(receipt, indent=2, allow_nan=False) + "\n")
    tmp.replace(a.output)
    print({label: {route: item["passed"] for route, item in case["routes"].items()}
           for label, case in receipt["cases"].items()})
    print({"direct_legacy_archive": receipt["direct_legacy_archive"]["passed"]})
    return 0 if receipt["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
