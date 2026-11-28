"""Compare this converter with a clean, locked HUPO-PSI Rust reference implementation.

The caller supplies the checkout, target and output directories. Only the target and output
directories are written. Conversion logs, per-entity comparison totals and hashes identify
which reader or writer produced each result. Requires the public_reader_e2e.py dependencies.
"""
import argparse
import json
import os
import subprocess
from pathlib import Path

from public_reader_e2e import compare, entities, file_hash


def build(reference, target, work):
    command = ["cargo", "build", "--release", "--locked", "--no-default-features",
               "--example", "convert", "--message-format=json", "--target-dir", target]
    with (work / "reference-build.log").open("w") as log:
        result = subprocess.run(command, cwd=reference, check=True, stdout=subprocess.PIPE,
                                stderr=log, text=True)
    libraries = {}
    writer = None
    for line in result.stdout.splitlines():
        row = json.loads(line)
        if row.get("reason") != "compiler-artifact":
            continue
        name = row["target"]["name"]
        if name in {"mzdata", "mzpeak_prototyping"}:
            for file in row["filenames"]:
                if file.endswith(".rlib"):
                    libraries[name] = Path(file)
        if name == "convert" and "example" in row["target"]["kind"]:
            writer = Path(row["executable"])
    assert writer and len(libraries) == 2, "missing build artifacts"
    adapter = Path(__file__).with_name("upstream_reference") / "export.rs"
    exporter = work / ("upstream-export" + (".exe" if os.name == "nt" else ""))
    command = ["rustc", "--edition=2024", "-C", "opt-level=2",
               "-L", f"dependency={libraries['mzdata'].parent}"]
    for name, file in libraries.items():
        command += ["--extern", f"{name}={file}"]
    subprocess.run([*command, adapter, "-o", exporter], check=True)
    return writer, exporter, {name: file_hash(file) for name, file in libraries.items()}


def run(command, logfile):
    with logfile.open("w") as log:
        return subprocess.run(command, stdout=log, stderr=subprocess.STDOUT).returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("reference", "target", "converter", "output"):
        parser.add_argument("--" + key, type=Path, required=True)
    args = parser.parse_args()
    ref, target, converter, work = map(Path.resolve, (args.reference, args.target, args.converter, args.output))
    work.mkdir(parents=True, exist_ok=True)
    if subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=no"], cwd=ref):
        parser.error("the reference checkout has modified tracked files")
    source = ref / "small.mzML"
    reference_entries = entities(source)
    writer, exporter, libraries = build(ref, target, work)
    receipt = {
        "reference_commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ref, text=True).strip(),
        "reference_rust_libraries": libraries, "reference_writer_sha256": file_hash(writer),
        "reference_reader_adapter_sha256": file_hash(exporter), "candidate_sha256": file_hash(converter),
        "source_sha256": file_hash(source), "cases": [],
    }
    variants = [("reference-point", writer, []), ("reference-basic", writer, ["--chunked-encoding=basic"]),
                ("reference-delta", writer, ["--chunked-encoding=delta"]),
                ("reference-numpress", writer, ["--chunked-encoding=numpress"]),
                ("candidate-lossless", converter, ["--lossless", "--no-chromatograms"]),
                ("candidate-point", converter, ["--layout", "point", "--no-chromatograms"]),
                ("candidate-default", converter, ["--no-chromatograms"]),
                ("candidate-nonumpress", converter, ["--no-numpress", "--no-chromatograms"])]
    for label, encoder, flags in variants:
        folder = work / label
        folder.mkdir(exist_ok=True)
        archive = folder / "encoded.mzpeak"
        command = [encoder, source, "-o", archive, *flags]
        if encoder == converter:
            command.append("--force")
        row = {"mode": label, "writer_exit": run(command, folder / "encode.log")}
        receipt["cases"].append(row)
        if row["writer_exit"]:
            continue
        row["archive_sha256"] = file_hash(archive)
        decoded = {}
        for reader, command in (("reference", [exporter, archive, folder / "reference.mzML"]),
                                ("candidate", [converter, archive, "-o", folder / "candidate.mzML",
                                               "--no-chromatograms", "--force"])):
            row[reader + "_exit"] = run(command, folder / (reader + ".log"))
            if not row[reader + "_exit"]:
                decoded[reader] = entities(folder / (reader + ".mzML"))
                row[reader + "_vs_input"] = compare(reference_entries, decoded[reader])
        if len(decoded) == 2:
            row["same_archive_reader_comparison"] = compare(decoded["reference"], decoded["candidate"])
        cross = row.get("same_archive_reader_comparison", {})
        row["passed"] = (cross.get("common") == len(reference_entries) and
                         cross.get("identical_primary") == len(reference_entries) and
                         not cross["only_independent"] and not cross["only_candidate"])
        if label == "candidate-lossless":
            original = row.get("candidate_vs_input", {})
            row["passed"] &= (original.get("identical_primary") == len(reference_entries) and
                              not original["only_independent"] and not original["only_candidate"])
    (work / "summary.json").write_text(json.dumps(receipt, indent=2) + "\n")
    for row in receipt["cases"]:
        readers = row.get("same_archive_reader_comparison", {})
        print(row["mode"], row["writer_exit"], row.get("reference_exit"), row.get("candidate_exit"),
              readers.get("common"), readers.get("identical_primary"), flush=True)
    return any(not row.get("passed") for row in receipt["cases"])


if __name__ == "__main__":
    raise SystemExit(main())
