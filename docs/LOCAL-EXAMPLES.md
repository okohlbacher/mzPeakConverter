# Local converter checkout and examples

The source checkout was `mzPeak/mzPeakConverter` under the user's project folder, branch
`revendor/40c6552` at `d0d96585c26534f8099e8ac08aa8ac57199d25fd`, with an uncommitted
October 2026 dependency and bounded-error encoding experiment. The full tracked tree at that
commit is an ancestor of the release work. [Local branch inventory](../tests/corpora/local-history.tsv)
records the other local tips for research and recovery, including branch tips in a parallel history.

## Example coverage

[Fixture manifest](../tests/corpora/local-examples.tsv) records the original path, size, SHA-256
and replay case for all 20 externally kept examples. The files remain in the supplied checkout.
The Shimadzu results occupy approximately 23 GB. The path-exact fixture checks use Python 3.11 or
later, NumPy and PyArrow.

```sh
python3 tests/local_examples_e2e.py target/release/mzpeak-convert "$LOCAL_CONVERTER_CHECKOUT" "$SCRATCH" --verify-hashes
python3 tests/local_examples_e2e.py target/release/mzpeak-convert "$LOCAL_CONVERTER_CHECKOUT" "$SCRATCH" --match DIA_Hela_20ng
python3 tests/local_examples_e2e.py target/release/mzpeak-convert "$LOCAL_CONVERTER_CHECKOUT" "$SCRATCH" --case legacy-imaging-archive --imaging-source "$PROCESSED_IMZML"
python3 tests/local_examples_e2e.py target/release/mzpeak-convert "$LOCAL_CONVERTER_CHECKOUT" "$SCRATCH" --case wavelength-archive --wavelength-source "$AGILENT_DAD_MZML"
```

The harness uses throwaway outputs and streams XML spectra. For a full run, allow room for two
large mzML exports in the scratch directory. An explicit `--native` executes the LabSolutions IO
route using copies of the two source LCDs. That route needs the [Windows Shimadzu runtime and glue](../glue/shimadzu/README.md).

| Source checkout example | Regression or evidence |
|---|---|
| Three LabSolutions exports (HeLa DIA 20 ng, HeLa DIA 100 ng, blank-centroid) | Lossless conversion, archive export, exact mzML MS native IDs, spectrum order, m/z and intensities |
| Three historical `.from-mzml.mzpeak` results | Re-export compared against their original mzML, including native IDs and exact intensities. The m/z tolerance allows for legacy fitted grids |
| HeLa DIA 20 ng and 100 ng floating-point `.native.mzpeak` results | Archive-to-mzML compared with the corresponding LabSolutions export. Spectrum pairing is by acquisition order across the vendor and mzML lanes, and peak intensities must match exactly |
| Four paired DIA `.pre-fix-0.9.0` and `.pre-iomodule5` archives | Negative oracle for LabSolutions IO 3.8.4.6016. The replay counts both shift and clipping and compares the common m/z prefix. Pre-fix 0.9.0 retains the older 1e-4 Da m/z scale with up to 5e-5 Da residual, while pre-IO 5 retains the MassHigh axis |
| Blind and HEK native archive pairs | Compare every available signal value between the two archived versions; both pairs exercise historical read/export. These runs have no mzML oracle in this checkout |
| Two HeLa DIA `.lcd` acquisitions | Hash against the manifest; optionally convert the scratch copy with IO 5.0, then export and compare with the independent LabSolutions mzML |
| `Example_Processed.img.mzpeak` | Read packed Parquet independently, check nine native IDs, nine pixel positions and 36,856 rows including historical zero masks. With the matching imzML and .ibd, test that all 23,370 nonzero m/z and intensity pairs match the packed archive and that all 75,591 source pairs match the current lossless archive export |
| `has_uv.mzpeak` | Read packed Parquet independently, check primary MS native IDs and all 24,310 centroid rows, 520 DAD wavelength native IDs with 96 samples each, and the TIC/DAD trace IDs. With the original ProteoWizard Agilent mzML, match each current export array exactly by native ID and compare all stored historical points at their original float widths, including both TIC and DAD chromatograms |
| Both packed archives | A modern CLI export refuses pre-0.7.0 packed metadata with a reconversion diagnostic and leaves no output |

The release replays used the original files in the reference fixture checkout at `2ee2589`. The separate exploratory imaging header used in the first RC8 comparison has SHA-256 `7386af003f45d7f6b17fd74a786305151dcb5048cd9fcc7c5c0de945c472ce02`.

| Source | SHA-256 |
|---|---|
| `Example_Processed.imzML` | `066671590f01d4820b7ac5bd1f669d23dca04a91e40c08a35f7d0c6d6c729480` |
| `Example_Processed.ibd` | `1a5410dd26e844f714b53db7506d8474a40af37323bf19396df68ea7733ded9a` |
| `TOFsulfasMS4GHzDualMode+DADSpectra+UVSignal272-NoProfile.mzML` | `dc3e26d2f67d1e647e6d6ebc415f5e883c5aea2747f574333ad5f8e888bcc8ed` |

The original checkout's five committed `tests/data/` files are byte-identical in the release tree.
They exercise 1e-4 and 1e-9 lattices (`tests/mz_lattice_mzml.rs`), 32/64-bit signal typing
(`tests/fidelity.rs`, `tests/lossy_options.rs`), Thermo RAW (`tests/thermo_raw.rs`) and per-peak
mobility in centroided PASEF mzML (`tests/ims_centroid_mobility_array.rs`). Companion public and
synthetic fixtures are indexed in [the fixture README](../tests/fixtures/README.md).

## How the checkout's findings map to the release

| Source | Current location or status |
|---|---|
| `HANDOFF.md`, `PLAN.md`, `BACKLOG.md`, `NATIVE-TOF-DESIGN.md`, `GRID-FACET-DESIGN.md`, `docs/PLATFORM_SUPPORT.md` | Existing tracked project history. The June handoff describes legacy CLI subcommands and older data layouts. Use the [current manual](USER_MANUAL.md) for commands and [draft 6 conformance notes](DRAFT6-CONFORMANCE.md) for current rules |
| Runtime lane and corpus branch work | TDF/TSF/BAF, native TOF/IMS, vendor metadata, auxiliary policies, wavelength/chromatograms and corpus-driven encoding are represented in the corresponding Rust modules, `tools/corpus_reconvert.py`, `tools/test_harness.py` and release tests |
| Older layout and tool branches | Kept as provenance in the branch inventory. Agilent file-direct codec and grid are now in `src/agilent_profile.rs`, [AGILENT_FILEDIRECT.md](AGILENT_FILEDIRECT.md) and the Agilent tests. TIMS recalibration is in `src/tims_mobility.rs` and its tests. Later layouts supersede packed metadata and per-scan TOF delta |
| `perf/decode-and-more` and the WIP mzdata 0.66.7 branch | Historical prototypes for low-level decode timings, CLI ergonomics and a former mzdata pin. The maintained release path uses the current reader and code, and timings are measured independently of those methods |
| Dirty `src/intensity_precision.rs`, `tests/lossy_options.rs` | Adapted into a scoped, opt-in release feature and a checked regression. The new rounding retains subnormal values and finite endpoints, and rounds ties to even. Direct plain or gzipped mzML to mzPeak is supported |
| Dirty `--mz-ppm` experiment | Historical benchmark only. The rebased writer's upstream policy does not provide `fit_relative`. Reintroducing this option needs positive finite axis checks, u32 span checks, writer-path tolerance checks with absolute error, and explicit proof that all fallback encodings keep the requested bound |
| Dirty vendored reference and dependency changes | Historical re-vendor tested upstream `40c6552` and mzdata Unicode/header/parser issues. The release has a separate current dependency and conformance review. The October issue drafts capture the old observed behavior |
| Backup scripts, build/install logs, SDKs, host settings, cache and editor files | Local operational material. Existing parameterized tools and platform documentation preserve the portable workflow. The ignored environment and binary payload remain in the source checkout |

## October bounded-error benchmark

The [October report](notes/lossy-bench-2026-10-23/README.md), assessment, issue drafts and all
three raw TSVs were retained. The experiment's 178 paired conversions measured a 9.77% aggregate
reduction (26,154,545,014 to 23,600,174,275 bytes), with both m/z and intensity options where
applicable. The old 32-bit experiment produced larger archives for 126 of 166 paired rows.
These are measurements of the historical builds and input set. The reference-default TSV omits
Thermo and Windows-only runs as described in the report. The tracked benchmark scripts now take
a corpus root and use isolated scratch directories.

```sh
# This release's intensity-only experiment. Use a fresh TSV for a different candidate.
python3 tools/bench/bench.py target/release/mzpeak-convert "$SCRATCH" intensity-only.tsv \
    --corpus "$CORPUS_DATA" --candidate='--intensity-rel-error 0.001'
# The history-compatible two-flag benchmark uses the original converter binary.
python3 tools/bench/bench.py "$HISTORICAL_CONVERTER" "$SCRATCH" historical-replay.tsv \
    --corpus "$CORPUS_DATA"
```

## Replay results and historical negative controls

The frozen macOS 0.19.0-rc.8 replay checked all 20 manifest entries (24,541,642,570 input
bytes), with 18 evaluated conversions or archive checks and two native LCD inventories. Its
receipt records zero failures and candidate SHA-256
`acd9dee56b6fd907c6d110de341b5db979925cffeb47d40b38909fb385735d99`. The 100 ng and
20 ng LabSolutions exports retained all 278,421,588 and 279,707,903 m/z and intensity
pairs, respectively, through lossless import and mzML re-export. Their archived native and
mzML-sourced positive controls matched every paired intensity and met the specified m/z
tolerance. The blank-centroid round trip matched all 2,452,010 pairs.

An independent Parquet read of the first 16 spectra in each of the eight DIA archives
established the stored layouts, observed shifts and historical footer defects. A second
comparison of the frozen RC8 exports with the complete vendor-source spectra produced
the following counts. `Max m/z residual` compares the common m/z prefix, where the old
library sometimes clipped the last peak.

| Run | Archived negative | Spectra paired | Shifted | One point short | Equal length, shifted | Shifts by 1 / 3 / 7 | Max m/z residual |
|---|---|---:|---:|---:|---:|---:|---:|
| HeLa DIA 100 ng | pre-fix 0.9.0, coarse m/z | 22,113 | 22,113 | 21,990 | 123 | 2,645 / 19,024 / 444 | 5.00000001e-5 Da |
| HeLa DIA 100 ng | pre-IO 5, MassHigh | 22,113 | 22,113 | 21,990 | 123 | 2,645 / 19,024 / 444 | 0 Da |
| HeLa DIA 20 ng | pre-fix 0.9.0, coarse m/z | 21,500 | 21,500 | 21,353 | 147 | 923 / 20,139 / 438 | 5.00000001e-5 Da |
| HeLa DIA 20 ng | pre-IO 5, MassHigh | 21,500 | 21,500 | 21,353 | 147 | 923 / 20,139 / 438 | 0 Da |

The two pre-fix archives and the two historical mzML-sourced archives also declare zero
chromatogram points in their Parquet footers, although the tables have 1,770 rows (100 ng)
or 1,720 rows (20 ng). Both later native versions declare the actual count. The direct
read checks the archives independently of the RC8 reader. The complete negative-control
comparison reports what the RC8 reader exports from those historical bytes.

Both LCD files were hashed and inventoried directly. Each contains 157 OLE streams,
centroid data and zero profile-data bytes. Native conversion from those raws was
skipped on macOS because the LabSolutions IO reader requires Windows. The Blind and HEK
results compare paired historical archives because independent vendor mzML exports for
those samples were unavailable in the supplied checkout. The DIA spectrum comparisons
establish signal pairing and, on the same mzML route, native spectrum IDs. They do not
establish field-by-field equality of all vendor metadata.

All 20 input files were rehashed after the replay and still matched the manifest byte for byte.
The source checkout remained at its original commit with its pre-existing working diff.

The RC11 replay used frozen source `07caac3` and macOS executable SHA-256
`01ce397f0c8fe17e80ba48ca6dc0eab0eb085fce0de5fd79e683f71a5f3077e2`.
All 20 input hashes and the separate imzML, IBD and optical references matched.
The four archived negative controls reproduced their historical intensity shifts and
clipping. A fresh independent rehash after the workstation restart confirmed the
same 24,541,642,570 bytes and 20 example logs. The source checkout retained its
existing working changes. See `local-checkout/` in the release evidence bundle.

The RC11 Windows package also converted copies of both original LCD acquisitions with
LabSolutions IO 5.0.0.0. Comparison against the independent LabSolutions mzML exports
covered 22,113 spectra at 100 ng and 21,500 spectra at 20 ng. All 558,129,491
intensities matched exactly. The maximum absolute m/z error was 1.875 × 10⁻⁷ Da
(rounded up). Source and scratch copies retained their input digests.
[Release results](DRAFT6-RESULTS.md)
