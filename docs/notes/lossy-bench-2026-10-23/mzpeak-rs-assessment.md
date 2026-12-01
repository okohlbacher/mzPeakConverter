# Assessment: filiprumenovski/mzpeak-rs ("bounded-error integer storage" proposal)

Date: 2026-10-23. Reviewed: mzpeak-rs @ `54ea4d3` (2026-10-22), cloned to `repo/`; reference
implementation HUPO-PSI/mzPeak @ `40c65521` (the commit he pins; = upstream main of 2026-10-18,
`mobiusklein/mzpeak_prototyping` now redirects there), cloned to `ref/`; spec
HUPO-PSI/mzPeak-specification main @ `635b008` (2026-10-19), cloned to `spec/`. All paths below are
relative to the reviewed checkouts (`repo/` = mzpeak-rs, `ref/` = the reference implementation, `spec/` = the specification).
Read-only; nothing was built or run.

## Bottom line

- The archive he benchmarks is **not an mzPeak archive**. He says so himself: format
  `experimental-mzpeak-schema-lab-1`, `"mzpeak_conformant": False`, no `mzpeak_index.json`, signal in a
  custom `signal.bin` + zstd-JSON index, not Parquet. Unmodified official readers cannot open it.
- The **encoder is closed source**. The repo has the decoder, the Python adapter, a PyInstaller
  driver and the evidence. The encoder (`fast_raw`), the metadata writer (`native_metadata`) and the
  RAW reader rawr-ms are private. The repo's own Rust crate writes yet another format ("mzPeak v2":
  `mimetype`, `manifest.json`, `peaks/peaks.parquet`), which is not the PSI spec either.
- The **math is sound**, and the validation is unusually thorough: every point checked against
  Thermo RawFileReader, 3.36 G points, max 0.00919 ppm / 0.0999999 %.
- The **headline numbers compare a lossy codec with the least compact lossless configuration** of
  the reference example converter: point layout, f64 m/z, no zero masking. He never ran the
  reference's own lossy options (numpress-linear chunks, Numpress SLOF intensity, null-marking,
  grids). Most of the **5x speed comes from the private rawr-ms reader**: with the Thermo vendor
  reader his pipeline is only **1.74x** faster.
- The idea itself is **mostly expressible in the current spec**:
  - The m/z quantizer is exactly an `MS:1003824` linear grid with a slope chosen from an error budget.
  - The log-intensity quantizer is a scale-free, tunable cousin of Numpress SLOF (`MS:1002314`).
    It would need one new CV term: either a "log grid" model under `MS:1003822`, or a new opaque
    `chunk_transform`.
- Worth adopting **as optional, declared-lossy encodings**. It is not a reason to change the format,
  and the code cannot be adopted as it stands.

---

## 1. What does mzpeak-rs write? Is it mzPeak?

**Archive layout.** The archive is written by `converter-binary/convert.py`:

| Member | Content | Evidence |
|---|---|---|
| `signal.bin` | Concatenated, individually zstd-compressed field blobs (custom binary) | convert.py:54-61 |
| `signal.index.zst` | zstd JSON: per spectrum `fragments[]`, each with 2 `fields` (m/z, intensity): offset, size, dtype, codec, quantizer {kind, origin, step} | convert.py:85; python-adapter/native/src/lib.rs:46-127 |
| `acquisition/*.parquet` | The reference-converter metadata tables (spectra/scans/precursors/selected ions, chromatograms) from a separate official-style conversion with the signal facets stripped | convert.py:108-123 |
| `acquisition/acquisition.json` | The would-be `mzpeak_index.json` content (`metadata` + `tables`), renamed | convert.py:124-132 |
| `manifest.json` | `format: experimental-mzpeak-schema-lab-1`, `mzpeak_conformant: False`, bounds, SHA-256 hashes, reference revision | convert.py:133-145 |

The archive is ZIP_STORED, which the spec requires (spec/docs/foundations/container.md:35). It breaks
these spec MUSTs:

- No `mzpeak_index.json` at the root (spec/docs/conformance.md "Minimum archive").
- The signal is not Parquet: no array index, no `point`/`chunk` layout, no page index
  (conformance.md items 2, 4, and "Conformant writer").
- SHA-256 instead of the required SHA-512 member checksums (conformance.md "Basic Integrity").

**Classification.** It is a different format that borrows the name and reuses the official
*metadata* tables. It is not a superset. The author is explicit about this:

- README: "Its archives require the adapter; unmodified official readers cannot open them."
- WRITEUP "Failures and limitations": "The custom archive is lossy and is not an official mzPeak file."

**Readers.** Neither the official Python reader nor the Rust reference implementation can read it.
The adapter (`python-adapter/src/mzpeak_compat/adapter.py:35-79`) subclasses the pinned official
`MzPeakFile`, builds a virtual `mzpeak_index.json` from `acquisition.json`, and replaces the signal
path with a ctypes call into its own Rust decoder (`mzlab_decode`, lib.rs:561).

- No TypeScript, C++/OpenMS or Rust reader exists.
- The adapter covers a tested subset of the Python API. SQL/DuckDB, URI inputs and wavelength data
  are excluded (README "Compatibility scope").

**The crate in the same repo is a third format.** docs/SCHEMA_V2.md and
src/dataset/writer_impl.rs:203,764 write `mimetype` `application/vnd.mzpeak+v2`, `manifest.json`,
`spectra/spectra.parquet` and `peaks/peaks.parquet`. This January 2026 code is not the PSI layout
either, and the study does not use it (WRITEUP: "these timings do not measure the current
`mzpeak-rs` crate").

## 2. Is the method correct?

### m/z quantizer

The decoder computes `x̂ = origin + step·q` (lib.rs:394), where `origin = b` is the block minimum and
`step Δ = 2·b·εq`. The derivation is in WRITEUP "Error bounds".

- **Correctness.** `|x̂−x| ≤ Δ/2 = b·εq ≤ x·εq`, because `x ≥ b`. The relative bound therefore holds for
  every m/z in the block. The step is a fixed absolute quantum per block. The relative error
  shrinks with m/z within a block: at x = 10b the error is εq/10. So it is <0.01 ppm across the
  whole range, but it over-spends about log2(x/b) bits at the high end of a block.
- **Budget.** `εq = (ε−εr)/(1+εr)` with ε = 1e-8 and a 10 % reserve for reader error (εr = 1e-9).
  The 0.01 ppm is a total including RAW-reader deviation. rawr-ms computes m/z itself
  (`calibration_policy: physical_source_event`, convert.py:140-142) and may differ from the vendor
  by up to 0.001 ppm.
- **Quanta.** εq ≈ 9e-9 gives a step of 9e-7 Th at b = 50, 1.8e-6 Th at b = 100 and 1.8e-5 Th at
  b = 1000. Codes are delta-coded with byte shuffle (codec `DeltaShuffle`, lib.rs:439-466).
- **Comparison with ours.** Our numpress-linear bound on Astral MS2 is ≤ 0.0022 ppm, so his m/z is
  about 4.5x coarser. Both are about 100x below Orbitrap mass accuracy, so neither matters
  analytically. It does matter for bytes: about 2 bits per point.
- **Unused variant.** The decoder also supports a `MassLog` m/z quantizer, `x̂ = origin·exp(step·q)`
  (lib.rs:403). It is unused in the measured configuration.

### Intensity quantizer

The decoder computes `x̂ = b·exp((q−1)·h)` for q ≥ 1, and q = 0 gives exactly 0 (lib.rs:395-401).
Here `h = 2·ln(1+εI)`, εI = 1e-3, and b is the block's smallest positive value.

- **Correctness.** `x̂/x ∈ [1/(1+εI), 1+εI]`, so the 0.1 % claim is correct by construction. The
  measured maximum was 0.0999999 %.
- **Bits.** About 12.2–13.5 bits per code for dynamic ranges of 1e4–1e10, before bit packing and
  zstd.
- **Zeros.** Zero is a reserved code and is exact. An all-zero block uses the `AllZero` quantizer.
  Sparse blocks use a zero-gap/value stream (`ZeroRuns`, lib.rs:206-251, 472-503).
- **Prior art in the spec.** The closest is **Numpress SLOF** (`MS:1002314`): a 16-bit fixed-point
  `log(x+1)`, already listed in the spec as an opaque intensity transform
  (spec/docs/layouts/chunked-layout.md:392-405) and implemented in the reference implementation
  (`--intensity-numpress-slof`, ref/examples/convert.rs:190-194; ref/src/writer/builder.rs:458).
  - SLOF error is 0.011–0.018 % for maxima of 1e6–1e10, which is better than his 0.1 %.
  - SLOF's error grows for x ≲ 10 because of the `+1`.
  - His per-block origin makes the codec scale-free and the precision tunable. That is the real
    improvement over SLOF.

### Block independence

- Fragments hold at most 16,384 points (lib.rs:138-141). Each field is its own zstd frame with its
  own quantizer parameters, so any spectrum decodes alone.
- Random access goes through an **eagerly parsed JSON index**. On Astral it takes 4.12 s to open
  versus 1.84 s for the official reader (README "Query speed").
- There is no m/z-range pruning: blocks are point-count slices, not m/z chunks with min/max
  statistics.
- There is no Parquet, so no DuckDB/SQL and no predicate pushdown.

### Edge cases and coverage

| Case | Behaviour | Evidence |
|---|---|---|
| Negative, NaN, Inf input | **Rejected**: the conversion fails rather than degrading | WRITEUP "Storage design": "Unsupported, nonfinite or negative input values are rejected" |
| m/z ≤ 0 | Impossible: the decoder requires origin > 0 | lib.rs:274-277 |
| Empty spectrum / single point | Handled: count 0 means no fragments; a delta codec stores n−1 deltas plus `first` | lib.rs:194-198, 445-450 |
| Unsorted m/z | The delta codec needs non-decreasing codes (`cumulative += base + q`, unsigned). The encoder presumably falls back to `Baseline` shuffle. The source is not available to verify. | lib.rs:457-463 |
| Distinct m/z closer than Δ | They collapse to the same code. This is legal under the bound but changes the data. | quantizer definition |
| Huge dynamic range | Fine (log codes, u64 check ≤ 2^53) | lib.rs:383-392 |
| Ion mobility, extra arrays | **Not supported**: exactly 2 fields per fragment (`fields: [Field; 2]`); `auxiliary_arrays` forced to `[]` | lib.rs:44, 134; convert.py:34-36 |
| Vendor formats | **Thermo RAW only**. Packet type 19 is unsupported and fails. | converter-binary/README.md |
| Chromatograms, precursors, isolation windows, scan metadata | Copied from the reference-style metadata conversion, so the same coverage as the official converter. Astral30 (PXD046453) failed instrument metadata in all three converters. | convert.py:108-145; RESULTS.md |
| Thermo centroid stream beside the profile | Not stored. The official default does not store it either. Our 0.18.0 does. | |
| Profile zeros | All kept (162.6 M on Astral). The official default stores fewer. | README "Signal error" |

### Validation evidence

This is strong for numerical fidelity:

- Every point of 12 accepted native archives, about 3.355 G points, was compared against Thermo
  RawFileReader at the *total* limit.
- Full error histograms are published (evidence/astral-fidelity.json, hela-fidelity.json).
- The Astral adapter was cross-checked against the official archive: 1.392 G points.

Gaps:

- No downstream ID, FDR or quantitation test. The author states this.
- The official Astral archive was validated only against his own decoder, not against the RAW.

### Benchmark fairness

The baseline is `runtime/reference/target/release/examples/convert` at 40c65521
(evidence/execution.json) with no encoding flags and Zstd 3. In that example converter this means:

- the **point layout** (chunked is opt-in, `ref/examples/convert.rs:252-279`);
- **f64 m/z** (`--mz-f32` off);
- intensity in the source dtype;
- **no null-zero masking** (`--null-zeros` off);
- no numpress, SLOF or grid.

The "delta" baseline is `--chunked-encoding delta:50`, still lossless.

Consequences:

- **The comparison is lossy against lossless.** A like-for-like baseline would be
  `--chunked-encoding numpress:50 --intensity-numpress-slof --null-zeros`, or a grid. It was not run.
- **The official default inflates the input.** It is **1.5–1.7x the RAW size** on QE-class files
  (HeLa 1.080 GB from 0.714 GB of RAW; QE Plus 3.25 GB from 1.93 GB). The aggregate saving of
  73.14 % is a byte sum dominated by these files. Fusion and Eclipse save only 41 %, Exploris 54 %.
- **The data type that matters most has no paired comparison.** Both large Astral DIA runs are out
  of the aggregate:
  - The official converter timed out at the 600 s campaign limit.
  - A single official Astral run (1,374 s, 11.07 GB) against native 5.47 GB is **−51 %**, not −70 %.
- **The speed is mostly the reader.** Native (rawr-ms) is 4.74x and the vendor-reader path is 1.74x,
  with the same encoder. The private reader therefore accounts for about 2.7x.
  - The encoder runs 6 threads (converter-binary/README.md).
  - Native RAM is up to 5.9x the official converter's (QE Plus 5.38 GB vs 0.91 GB; geometric mean
    1.72x, WRITEUP).
- **Repeat protocol.** The repeat count was reduced mid-campaign (7 → 3). This is documented in
  protocol-amendment.json.

## 3. Is "70 % smaller / 5x faster" plausible against an optimised converter?

These are cross-file ratios against RAW size. They are indicative only; the files differ.

| Instrument | His native ÷ RAW | Official default ÷ RAW | Ours 0.17.2 ÷ RAW (corpus file) |
|---|---:|---:|---:|
| QE HF (HeLa) | 0.34 | 1.51 | – |
| Fusion Lumos | 0.26 (PXD046211) | 0.85 | 0.53 (PXD008952, 369 MB / 691 MB) |
| LTQ Orbitrap Velos | 0.38 (PXD005780) | 1.55 | 0.60 (PXD000001, 131 MB / 220 MB) |
| Q Exactive Plus | 0.42 (PXD002370) | 1.68 | 0.56 (MTBLS14885, 70 MB / 127 MB) |
| Astral DIA | 0.25 (60 min, PXD049028) | 0.51 | 0.42 (15 min ProteoBench, 1.294 GB / 3.1 GB) |

Corpus sizes are from `~/Claude/mzpeak-example-data/data/general-ms/thermo-*`.

- **Storage.** Against our converter, a saving of about **25–50 %** is plausible, not 70 %. The
  likely contributors:
  1. Intensity: f32 (32 bits before BSS and zstd) versus about 13.5-bit log codes. This is likely
     the largest share.
  2. A 4.5x coarser m/z quantum.
  3. Bit-packing and per-block tuning.

  He keeps every zero whereas we mask zero runs. That works *against* him, and cheaply.
- **Speed.** A 5x speed-up over us is plausible only through rawr-ms, which is not available. Our
  Thermo lane, like his vendor path, goes through RawFileReader. Expect at most his **1.7x** from the
  encoder and writer.
- **Real gains that remain.** Even so, the log-intensity codec and error-budgeted m/z slope are
  genuine wins that the official converter, and we, do not exploit today.

## 4. Compliant, subset, or deviation?

**It is a deviation (a non-conformant format).** The metadata Parquet tables are reused unchanged.
The signal container is entirely outside the spec.

What it would take to express the idea *inside* the spec:

| Element | Spec status | Change needed |
|---|---|---|
| m/z: block-min origin, error-budgeted step, delta-coded integer codes | **Already expressible** as an `MS:1003824` linear grid row: params `[intercept=b, slope=Δ, scale=1]`, uint32 indices delta-encoded, as the spec mandates (chunked-layout.md:254-320). At εq ≈ 9e-9 a u32 index spans up to 78·b, so any 50-Th chunk or whole spectrum fits. | **None.** It is a writer choice: pick the slope from an error budget instead of fitting `(high−low)/2^32`. The spec already says a writer SHOULD let users set an error threshold (chunked-layout.md:307-309). |
| m/z `MassLog` variant | Not defined | Optional new grid model "logarithmic grid interpolation" under `MS:1003822` |
| Intensity: per-block log codes, 0 reserved for zero | Not defined. Nearest: Numpress SLOF `MS:1002314` as an opaque transform. | **New CV term**. Option (a): a grid model `MS:10038xx "logarithmic grid interpolation"` with params `[origin, step]`, `f(0)=0`, `f(i)=origin·exp(step·(i−1))`, applied to the intensity array (the spec already allows grids on secondary arrays). Option (b): a new opaque `chunk_transform` (`intensity_<name>_bytes`) whose byte header carries origin/step/bit width, as Numpress embeds its fixed point. Option (a) keeps Parquet BSS/zstd and needs no opaque bytes. Option (b) allows bit-packing. |
| Bit-packed / zero-gap streams | Not in the spec. Parquet's own encodings (BSS, RLE/bit-packing on dictionary indices, null-marking for zeros) cover most of it. | Not needed if built on Parquet columns |
| Declaring the loss | `transformations` / `fidelity` are this converter's index keys, not in the spec. The spec has no normative "error bound" field. | Ideally a spec-level declaration of bounded loss (relative/absolute bound per array). It is worth proposing anyway; numpress and grids need it too. |

## 5. Could it be included? Pros and cons

**Where it fits.** It fits as an *optional, declared-lossy* encoding in the spec, the reference
implementation and our converter. It should not replace the default, and the code cannot be taken
as is.

Pros:

- **Storage.** Probably 25–50 % below our current Thermo archives on intensity-dominated data.
  - The intensity codec is scale-free with a guaranteed relative bound. SLOF is not scale-free.
  - Zeros are exact.
- **m/z needs no spec change.** We already write `MS:1003824` rows: the Shimadzu/lattice
  `grid-fit:1e-6Da`, see USER_MANUAL §9. Adding an "error-budgeted slope" mode (e.g.
  `--mz-grid-ppm 0.01`) on Thermo/Orbitrap chunks is a contained change. It may also be smaller
  than numpress-linear.
- **Readers already decode it.** `MS:1003824` decoding is implemented in the reference
  implementation (Rust/Python), in mzpeakts and in our tools. A log-grid model is about 3 lines per
  language: `origin·exp(step·(i−1))`.
- **Proof of rigour.** The validation methodology (every point against vendor, histograms, TIC
  drift) is a good template for any lossy mode we ship.

Cons and risks:

- **Lossy by default would contradict our invariant.** Our policy is "preserve as much as possible",
  with only declared, bounded transforms. Intensity at 0.1 % must be opt-in and recorded in
  `fidelity`. Downstream ID/quant equivalence is untested.
- **Reader burden if opaque.** A bit-packed opaque transform needs a codec in every language
  (Rust, Python, TS/mzpeakts, C++/OpenMS). The grid-model route avoids that.
- **Random access.** His layout (JSON index, no m/z chunks, no page index) is a regression against
  the chunked layout. Only the quantizers are worth taking, not the container.
- **Interaction with grids.** On TOF/timsTOF and Shimadzu we already store exact vendor integer
  indices (`MS:1003825`, the TDF chunk grid). A lossy m/z quantizer there gains nothing over the
  exact grid. It applies to Orbitrap/FT (f64 m/z) and to intensity everywhere.
- **Licensing and availability.** The repo is MIT OR Apache-2.0, but the encoder (`fast_raw`), the
  metadata writer and rawr-ms are **private**. `gh api repos/filiprumenovski/rawr-ms` returns 404,
  and converter-binary/build.py:43 says "Private reader implementation remains private". So:
  - Only the decoder (lib.rs, 650 lines) and the math are reusable.
  - The encoder would have to be reimplemented. That is straightforward from WRITEUP.
  - The 5x speed claim is not reproducible by anyone else.
- **Maturity.**
  - 69 commits, a single author (GitHub account created 2025-09). Activity came in two bursts:
    January 2026 (its own "v2" format crate) and 21–22 Oct 2026 (the study).
  - 1 star. The main `CI` workflow fails on every recent run (30/30): it references a nonexistent
    action `dtolnay/rust-action`. The adapter workflow passes, and a release-download validation
    workflow exists.
  - Binaries are unsigned (Windows) or ad-hoc signed (macOS). Version 0.1.0.

**Recommendation for the reply.** Acknowledge the careful validation, then make three points:

1. Ask for a lossy-for-lossy rerun against `--chunked-encoding numpress:50 --intensity-numpress-slof
   --null-zeros` (and the grid encoding) in the reference implementation, and against
   mzpeak-convert 0.18.0. Report it separately with the vendor reader, so reader speed and codec
   gains are not mixed.
2. Point out that his m/z scheme already is `MS:1003824`. Invite a spec PR for a
   "logarithmic grid interpolation" model term, or a bounded-log intensity transform, plus a
   normative loss declaration.
3. Ask whether the encoder and rawr-ms will be opened.

On our side, prototype `--mz-grid-ppm` (an error-budgeted `MS:1003824` slope) and an opt-in
log-intensity grid on the 15-min Astral run. Measure them against 1.294/1.344 GB and record the
bounds in `fidelity`.
