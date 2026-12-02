# Draft: a controlled `data_kind` `mzqc` for mzPeak

Status: DRAFT, not filed. Filing needs the owner's OK. Written 2026-12-02 against mzPeak 0.9
Draft 6 (spec commit cf1db416).

## Proposed text (for the data-kinds table and container.md)

> **`mzqc`**: an mzQC document (HUPO-PSI quality control, JSON, version 1.x; PSI-MS `MS:1003160`
> mzQC format) describing the quality of the run this archive holds. Entity type `other`. The
> member is not Parquet and is stored uncompressed, as every member. It SHOULD be named `run.mzQC`
> and placed at the archive root, and its index entry SHOULD carry the format parameter
> `{"accession": "MS:1003160", "name": "mzQC format"}` and the member's SHA-512 `checksum`. At most
> one member of data kind `mzqc` per archive. Its `inputFile` entries describe the run's original
> input files; they cannot carry a checksum of the archive itself, which embedding changes. A
> reader that does not process mzQC ignores the member.

## Why

- An mzQC is run-level metadata of exactly the kind `sdrf` already is: a small non-Parquet sidecar
  that travels with the run. A controlled data kind lets readers find it without matching names or
  parameters, and lets validators check it (JSON, mzQC version, checksum).
- Two writers already produce the same layout (FASTag 1.18 and mzpeak-convert `--mzqc`), so the
  term would name existing practice.

## Until it is accepted

Writers keep `data_kind` `other` plus the `MS:1003160` format parameter (not an `opt_mzqc` data
kind), so generic readers already treat the member as an ordinary `other` member and mzQC-aware
readers recognize it by the parameter. Once `mzqc` is in the table, readers should accept both
forms: `mzqc`, and `other` with `MS:1003160`.

## Open questions for the spec editors

- One mzQC per archive, or one per run when an archive holds several runs (not possible in 0.9)?
- Should a signed archive's provenance rows cover the mzQC like any other member (yes, by the
  current rule), and should adding one to a signed archive be described as a provenance event?
