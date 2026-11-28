# Vendored mzPeak reference implementation

The converter uses the Rust crate in [`vendor/mzpeak_prototyping`](../vendor/mzpeak_prototyping), based on [HUPO-PSI/mzPeak at `d094bc2456a1035ee5ddb4b6c979e9e650b2509b`](https://github.com/HUPO-PSI/mzPeak/tree/d094bc2456a1035ee5ddb4b6c979e9e650b2509b). On 2026-11-28, the HUPO-PSI repository and the historical mobiusklein URL resolved to this same main-branch commit. The reference repository has no Git tags, GitHub release, or changelog. Its Git history records the changes. [Upstream history since the previous vendor base](https://github.com/HUPO-PSI/mzPeak/compare/eb08ba054645421080940f1dbe6b0c8b5b0f2274...d094bc2456a1035ee5ddb4b6c979e9e650b2509b)

The last recorded vendor base was `eb08ba0`. The separate historical converter re-vendor used `40c65521dcfdc3d1df22c16f1ef18e6013fc6ef6`, 25 upstream commits after that base and six before `d094bc2`. Its notes identified absent run parameters, the historical default instrument key, and a signed grid error check. The current reference import accepts legacy run metadata without parameters, reads both instrument keys, and checks the magnitude of coordinate error against a grid tolerance. [Intermediate upstream history](https://github.com/HUPO-PSI/mzPeak/compare/40c65521dcfdc3d1df22c16f1ef18e6013fc6ef6...d094bc2456a1035ee5ddb4b6c979e9e650b2509b)

The source merge incorporates async facet and metadata-cache support, Float64 series time, indexed time descriptors, grid fitting and Numpress improvements, and provenance segment digests. The converter retains Arrow/Parquet 60.2.0 and its Draft 6 handling for selected-ion ownership, products, contacts, run and scan-settings metadata, row units, grid accessions and lossless fallbacks, and bounded row groups. The upstream reader visitor file split overlaps with these metadata paths, so the converter retains its visitor implementations. Upstream encoding defaults that conflict with these paths remain governed by the converter's writer configuration.

The reference's experimental `verify_signatures` example checks individual detached Ed25519 CMS signatures against byte digests using the embedded certificate public key. Full Draft 6 verification additionally covers whole-file and glob records, coordinate-safe digest inputs, trusted certificate chains, and supported algorithms beyond this prototype. The converter does not sign outputs. An archive rewrite copies an existing typed provenance table in its original row order when all named members retain their bytes. It omits the table with a warning when a signed member changes, a named member was absent from the input, or the signed scope cannot be read. Removing a proof also invalidates any other proof that names the removed table. The scope regression test compares the proof bytes across a no-op rewrite and checks omission after an MS-level filter changes a named facet. The verification example separately accepted a column-chunk signature produced by the pinned Python prototype with a synthetic Ed25519 key and rejected the same signature when the chunk offset moved by one byte. [Draft 6 provenance rules](https://hupo-psi.github.io/mzPeak-specification/schemas/provenance/)

## Standalone reference tests

The vendored manifest declares its example programs and locks dependencies. The upstream test inputs stay outside the converter's Git history. The following commands run the crate in a temporary copy with its pinned test fixtures. Run from the converter repository root.

```sh
scratch=$(mktemp -d)
git clone --quiet --no-checkout https://github.com/HUPO-PSI/mzPeak.git "$scratch/reference"
git archive HEAD vendor | tar -xf - -C "$scratch"
git -C "$scratch/reference" archive d094bc2456a1035ee5ddb4b6c979e9e650b2509b \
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
