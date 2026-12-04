# Vendored mzPeak reference implementation

The converter uses the Rust crate in [`vendor/mzpeak_prototyping`](../vendor/mzpeak_prototyping), based on [HUPO-PSI/mzPeak at `f8cdbd9`](https://github.com/HUPO-PSI/mzPeak/tree/f8cdbd9), main on 2026-12-04. The reference repository has no Git tags, GitHub release, or changelog; its Git history records the changes. [Upstream history since the previous vendor base `d094bc2`](https://github.com/HUPO-PSI/mzPeak/compare/d094bc2456a1035ee5ddb4b6c979e9e650b2509b...f8cdbd9)

The refresh of 2026-12-04 merged upstream's four commits by a per-file three-way merge (base `d094bc2`). They rename the spectrum spacing-model column to `polynomial_delta_coordinate_interpolation_parameters`, label the selected-ion intensity column `peak intensity`, give scan-settings targets an `id`, rename `software_reference`/`scan_settings_reference` to `software_id`/`scan_settings_id`, and fix reader panics on null grid rows and writer footer point counts. The converter's copy already had the footer and grid fixes. The renames change archives as described in the changelog; the reader accepts the old names, so earlier archives read as before.

The local delta against `f8cdbd9` is 35 files, 571 hunks, +10,730/−3,517 lines (before the refresh: 41 files, 636 hunks, +11,192/−4,053 against `d094bc2`). By category: no superseded hunks remain; 216 hunks of bug fixes upstream lacks; 198 hunks of features that could go upstream; 122 hunks specific to the converter (mostly the legacy point-grid and ims-chunked layouts, the MZP vocabulary and the converter's metadata policies); and 29 formatting or structural hunks, nearly all the reader visitor file split the copy does not take (upstream `02f49d9`, which also changes precursor output). The per-hunk inventory, the change ids, and an upstream pull request draft for each group of kept fixes and features are in [`notes/vendor-delta-2026-12-04.md`](notes/vendor-delta-2026-12-04.md). The previous bases were `eb08ba0`, `40c6552` (0.19.0) and `d094bc2` (2026-11-28).

The converter retains Arrow/Parquet 60.2.0 and its Draft 6 handling for selected-ion ownership, products, contacts, run and scan-settings metadata, row units, grid accessions and lossless fallbacks, and bounded row groups. Upstream encoding defaults that conflict with these paths remain governed by the converter's writer configuration.

`vendor/mzdata` is a `[patch.crates-io]` copy of mzdata 0.68.0 with seven patched files (about +146/−110 lines): the Thermo reader pin 0.8.2 and trailer trimming, imzML without UUID or checksum, mzML product isolation windows and array processing scope, and the mzML writer's processing references and scan `sourceFileRef`/`externalSpectrumID`.

The reference's experimental `verify_signatures` example checks individual detached Ed25519 CMS signatures against byte digests using the embedded certificate public key. Full Draft 6 verification additionally covers whole-file and glob records, coordinate-safe digest inputs, trusted certificate chains, and supported algorithms beyond this prototype. The converter does not sign outputs. An archive rewrite copies an existing typed provenance table in its original row order when all named members retain their bytes. It omits the table with a warning when a signed member changes, a named member was absent from the input, or the signed scope cannot be read. Removing a proof also invalidates any other proof that names the removed table. The scope regression test compares the proof bytes across a no-op rewrite and checks omission after an MS-level filter changes a named facet. The verification example separately accepted a column-chunk signature produced by the pinned Python prototype with a synthetic Ed25519 key and rejected the same signature when the chunk offset moved by one byte. [Draft 6 provenance rules](https://hupo-psi.github.io/mzPeak-specification/schemas/provenance/)

## Standalone reference tests

The vendored manifest declares its example programs and locks dependencies. The upstream test inputs stay outside the converter's Git history. The following commands run the crate in a temporary copy with its pinned test fixtures. Run from the converter repository root.

```sh
scratch=$(mktemp -d)
git clone --quiet --no-checkout https://github.com/HUPO-PSI/mzPeak.git "$scratch/reference"
git archive HEAD vendor | tar -xf - -C "$scratch"
git -C "$scratch/reference" archive f8cdbd9 \
  small.mzML small.mzpeak small.chunked.mzpeak small.numpress.mzpeak small.unpacked.mzpeak \
  has_uv.mzpeak diaPASEF.grid.mzpeak diaPASEF.ref.mzpeak Example_Processed.img.mzpeak test/data |
  tar -xf - -C "$scratch/vendor/mzpeak_prototyping"
(
  cd "$scratch/vendor/mzpeak_prototyping"
  cargo test --locked --lib
  cargo check --locked --examples
)
```

Use the converter's integration tests separately to exercise the production mzML, instrument, and archive paths. The Rust optional async and verification features are enabled for the standalone checks.
