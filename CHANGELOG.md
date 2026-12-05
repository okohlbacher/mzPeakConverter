# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/), and the project adheres to
[Semantic Versioning](https://semver.org/).

## [0.19.6] — 2026-12-05

- **Output change:** the exact square-root grid model attached to the m/z array (`MS:1003825`; mzML `--tof-grid`,
  SciEX, Shimadzu and Agilent grid lanes) is named `square root grid interpolation parameters`, its PSI-MS 4.2.18
  name, instead of `square root grid interpolation`. Readers resolve the term by accession; mzPeakViewer pins the
  name as a contract and is told.
Validator review of 0.19.3 (2026-12-05, `HANDOFF-census-reply-review.md`):

- **Output change, imaging:** `metadata.imaging` states `enabled: true`, the imaging profile's
  declaration (profiles/imaging.md, "Marking an archive as imaging"), beside the converter's
  `is_imaging: true`, kept for readers of earlier archives. Without `enabled` an archive was no
  imaging archive to the specification and a validator skipped every imaging check (all 8 imzML
  archives of the corpus). The converter reads either as the marker; the `.mzpeak` → `.mzpeak`
  rewrite of an archive marked `is_imaging` alone adds `enabled`. `ltpmsi-chilli` and `Test_P15_r2`
  still get no `IMS:1000046/47`: their imzML states no pixel size (the profile's SHOULD: omit one
  that cannot be determined; `--pixel-size` supplies it).
- **mzML export (regression in 0.19.3):** a scan that only refers to another spectrum gets no
  `scan start time` 0 again when its reference is written as `sourceFileRef` +
  `externalSpectrumID` (the USI of a ProteoWizard combineIMS frame's scans): the USI rewrite clears
  `spectrumRef` before the unstated-term marks, whose reference-only exemption looked at
  `spectrumRef` alone. The export of both Hela `-first-6-frames-combineIMS` archives wrote
  `scan start time` 0 on 336 reference scans each (0.19.2: none).
- **Output change, chromatograms:** an untyped chromatogram with any selection (a precursor, a
  product, or both), or without one but with an intensity array in detector counts, is an ion
  current chromatogram (`MS:1000810`, true of every ion trace), declared as
  `chromatogram-type-from-selections` / `chromatogram-type-from-intensity-unit` and marked on its
  own row by a user parameter `transformation` naming that entry. Through 0.19.5 a precursor made it
  selected ion monitoring whatever its activation, a precursor and a product selected reaction
  monitoring — guesses the mzML export then stated as the source's — and a product alone left the
  row untyped (`chromatogram_must`). Every chromatogram row is now typed. No corpus archive has such
  a chromatogram.
- **Output change, device traces:** a trace whose name says setpoint, valve, angle, position or
  composition, or holds a `%`, is typed by nothing — its stated unit, its bracketed unit and
  HyStar's trace type included (`Pressure Setpoint - [bar]`, `Flow Setpoint - [uL/min]`,
  `Temperature Setpoint - [degC]` were pressure / flow / temperature chromatograms); a HyStar trace
  of type 4/6/7 (pressure/flow/temperature) whose unit contradicts the type (type 4 in percent) is
  not that chromatogram. Both go to `vendor_device_traces.parquet`. No corpus trace changes.
- **Output change:** `vendor_device_traces.parquet` stores `parameters` and `array_parameters` as
  Draft 6 parameters (`accession` / `unit` CURIE strings, `name`, a plain `value`) instead of
  mzdata's serde form (integer accession, `controlled_vocabulary`, `{"String": …}`); a member in
  the old form reads as before.
- The archive reader names a term its column holds that mzdata's enums do not (an ion current
  chromatogram's `MS:1000810`) by the vocabulary's name: the mzML export wrote
  `<cvParam accession="MS:1000810" name=""/>`.
- **mzML input: the `<indexedmzML>` index is checked before it is followed.** Every mzML lane reads
  its spectra through the offset index, and mzdata took the stated `<offset>`s as they were. Each
  spectrum and chromatogram offset must now name its own element: one up to 1 KiB before it is
  moved to it (ThermoRawFileParser writes every offset and `<indexListOffset>` 3 bytes early,
  OpenMS its `<indexListOffset>` 1 byte early); when an offset names another element or none, the
  `<indexListOffset>` names no `<indexList>`, or the index lists fewer spectra than the
  `<spectrumList>` declares, the spectra are located by a scan of the file. One warning per file
  says what disagreed. Through 0.19.5 an offset on another spectrum's element wrote that spectrum
  in its place (a stale index; the spectra came out reordered, exit 0), and one inside a start tag
  read nothing (the file was refused). Indexes that are exact or only early read as before; the
  archives are byte-identical. The empty-parameter-group rewrite finds an `<indexList>` a few bytes
  after the stated offset too, and shifts that index.
- **mzML input: a `<fileChecksum>` that is not the file's SHA-1 is reported.** The SHA-1 of the file
  up to and including `<fileChecksum>` (the mzML definition) is compared with the stated value, and
  a disagreement is a warning (OpenMS writes `0`, Shimadzu LabSolutions hashes one byte too many).
  The value is never used: the input's `MS:1000569` is, as before, the SHA-1 of its own bytes, now
  taken from the same pass instead of a second read.
- **CV names follow the PSI-MS release `cv_list` declares (4.2.18).** Names come from the vocabulary
  mzdata embeds (4.2.11) and, for the terms 4.2.18 adds or names otherwise, from a table generated
  by `tools/gen_psi_ms_names.py` (24 terms, all new in 4.2.18; no term was renamed between the two
  releases). Column mappings are written under the current name of their accession like every
  parameter, whatever the writer or the input typed. 0.19.5 archives already state
  `MS:1000042` "peak intensity" and `MS:1003821` "polynomial delta coordinate interpolation
  parameters" (the stale names were 0.19.4's); instrument models keep the input's name.
- **Output change: every archive carries its own identifier** (FAIR item 2, owner decision
  2026-12-05). Each archive written gets a fresh random UUID (version 4) as
  `urn:uuid:<lowercase hyphenated>` in a user parameter `archive UUID` of `metadata.run.parameters`
  (no accession; the specification has no field for it yet, `metadata.id` is proposed). It
  identifies the archive, not its data: two conversions of one file differ, and every `.mzpeak` →
  `.mzpeak` rewrite (`--rt`, `--ms-level`, `--mz`, `--keep-aux`/`--drop-aux`, `--add-file`,
  `--mzqc`, a plain repack) draws a new one and records its input's as `derived from archive UUID`;
  an input without one (0.19.5 and earlier) gets no link, and the rewrite says so once. The mzML
  export writes neither parameter, and a conversion replaces any its source carried, so an archive
  never holds two. No two runs are byte-identical any more (they already differed in the ZIP
  timestamps); `MZPC_ARCHIVE_UUID` fixes the value for the test suite only. New dependency: `uuid`
  (`v4`), already in the tree through `cfb` and `mzdata`.

## [0.19.5] — 2026-12-04

- **Output change, lossless: smaller archives (size policy, owner decision 2026-12-04).** Every
  decoded value and all metadata are as before; only Parquet's page layout, encodings and zstd level
  move. On 16 corpus archives (3.92 GB) the archives are 4.1 % smaller (11 reconverted on the host:
  2,049 → 1,957 MB, −4.5 %; the 5 Windows-lane archives modelled with the same layout: −3.6 %), for
  +2 % conversion wall time over the 11 (imzML up to 2.8×, a few seconds). Per archive −0.15 %
  (Waters Synapt at zstd 12) to −15 % (LA-ESI imzML), −18 % on the 3.7 MB Shimadzu run.
  - Every table is written as Parquet format 1.0 (DataPage V1) instead of 2.0: a V2 page stores
    repetition and definition levels uncompressed (about 1 MB per list column on a 50 MB centroid
    run). Archives written before read as before.
  - A chunk facet's data pages are 1 MiB (the spec's recommendation) instead of 256 KiB; a column
    that keeps a dictionary stays at 256 KiB. Reading one spectrum decompresses the page that holds
    it: 2–4× the time per random spectrum read (1.6–3.8 ms measured), full scans 0–15 % faster.
  - Metadata tables: the integer index columns are delta-packed and the float columns byte-stream
    split, both with the dictionary off (it held nearly distinct values a second time; the vendored
    writer requested DELTA, which the global dictionary overrode). A grid's coefficients
    (`<axis>_grid.parameters`) are byte-stream split; the Thermo trailer facets' `ordinal` is
    delta-packed (`value_float` keeps its dictionary, smaller there).
  - The default `--zstd-level` is 9 (was 3); lanes at 22 (timsTOF ims-compact) and an explicit
    level or a config file's `zstd_level` (the corpus profiles at 12) keep theirs. The metadata
    tables and the Thermo side tables, written at 3 whatever the level through 0.19.4, are written
    at 9.
  - The mzML, imzML and Thermo lanes decide the intensity column per file on the encoding sample:
    byte-stream split (as before) or the dictionary, whichever the sample measures smaller; the
    `encoding_prescan` block records both arms' bytes under `measured_bytes.intensity` and the choice
    under `chosen.intensity` (also under `--no-numpress`, which used to skip the block). The two
    imzML runs of the sample take the dictionary (ltpmsi-chilli −14 %, LA-ESI −15 % of the
    archive, with the rest of this entry); every LC-MS run keeps byte-stream split.
  - The filter lane lays a rewritten facet out by the same rules (format 1.0 whatever the source's,
    1 MiB pages on chunk facets, 256 KiB on dictionary columns) and writes it at the converter's
    zstd level (9 by default; a fixed 5 through 0.19.4); `--zstd-level` (or a config file's
    `zstd_level`) applies there and is no longer reported as inert.
- **Output change (owner decision 2026-12-04):** a run without a chromatogram has no chromatogram
  members at all (`chromatograms_data`, `chromatograms_metadata` and their secondary facets, and
  their index entries); 0.19.0–0.19.4 wrote them present with zero rows, which the HUPO Python
  reader (upstream `f8cdbd9`) cannot open. Both validators pass either shape; archives with empty
  facets still read (inspection, mzML export, `--rt`, `--mz`), and the filter lane keeps an input's
  empty facets as they are.
- **Output change:** `spectra_data`'s schema is sampled only from spectra the writer routes to it
  (profile and unknown continuity), symmetric to the 0.17.0 peak-facet fix: a centroid spectrum's
  intensity type or extra per-peak arrays no longer type or add data-facet columns the facet never
  fills. A centroid-only run's empty `spectra_data` gets the default chunk schema.
- **Output change (spec revision of 2026-11-29, HUPO-PSI/mzPeak-specification `cf1db41`):**
  - A scan settings entry names its source files under `source_file_ids` (Draft 6's
    `source_file_references` through 0.19.4); archives with `source_file_references` or upstream's
    `source_file_refs` read as before, and a filter rewrite migrates them.
  - `--keep-contact`: a contact is stored as its `parameters` only, as the header states them;
    0.19.0–0.19.4 wrote the name and affiliation in Draft 6's `contact_name` /
    `contact_affiliation` fields, which read back (export, filter rewrite) as their `MS:1000586` /
    `MS:1000590` params. Conflicting values no longer stop a filter rewrite: both are kept.
  - The auxiliary-array struct of the vendored crate names its processing reference
    `data_processing_id` (upstream's name); the archive column already was `data_processing_id`.

- The vendored mzPeak reference implementation is refreshed from HUPO-PSI/mzPeak `d094bc2` to
  `f8cdbd9` (main, 2026-11-29; four commits). Upstream's spec renames change three things in every
  archive: the spectrum spacing-model column is `polynomial_delta_coordinate_interpolation_parameters`
  (was `polynomial_delta_coordinate_interpolation`, same MS:1003821, same values); the selected-ion
  intensity column is labelled `peak intensity` in the index (was `intensity`); and each scan-settings
  target carries an `id` (its position). An instrument configuration's scan-settings link is written
  under the spec's key `scan_settings_id` (was `scan_settings_reference`). No signal, metadata value
  or row group changed on 18 compared inputs (mzML, Thermo, timsTOF, imzML, Shimadzu, SCIEX SWATH,
  upstream's fixtures); archives written before read and export as before. Upstream's footer
  point-count and grid null-row fixes were already in the converter's copy.
- The local delta of the vendored crate shrinks from 636 to 571 hunks (+11,192/−4,053 to
  +10,730/−3,517 lines): superseded and formatting-only hunks are gone, the builder uses upstream's
  `*_mapping` names again, upstream's examples are restored, and `compare_paths` (now the converter's
  `examples/compare_paths.rs`) and the archive wall-clock lookup moved into the converter. Inventory,
  per-hunk categories and upstream PR drafts: `docs/notes/vendor-delta-2026-12-04.md`.
- mzML export: an instrument configuration's `<componentList>` is written in the schema's form —
  sources, analyzers, detectors, each kind in its stated order — and left out, with a warning,
  when it lacks a source or a detector (a Bruker or Agilent `.d` states its analyzers only), and an
  `<activation>`'s cvParams come before its userParams (mzdata wrote `collision energy` after the
  ion mobility window's userParams). Every timsTOF archive's export failed `mzML1.1.2_idx.xsd` on
  both; it validates now. Exports that were valid are byte-identical.
- An mzML whose chromatograms store 32-bit integer intensities gets a 64-bit float chromatogram
  intensity column when a TIC or base-peak chromatogram may be summed over its spectra, declared as
  `chromatogram-intensity-widened`: the Int32 column clamped the summed base peaks of 64-bit integer
  spectra (2^62 stored as 2^31 − 1; earlier releases stored nulls) and cut fractional ones. The
  source's integer values are held exactly.
- `--mz` recomputes the TIC and base-peak chromatograms the converter summed over the MS1 spectra
  (marked by the conversion step as their data processing and checked point for point against the
  spectra) from the cut spectra, and names them in `filter.mz.summed_chromatograms_recomputed`; a
  TIC or base-peak chromatogram the source carried is copied unchanged, with the warning naming it.
  Through 0.19.4 every chromatogram was copied and the summed ones no longer matched the spectra.
- Thermo: an SRM scan (filter scan mode `SRM`) without a positive `Master Scan Number` names no
  precursor spectrum. The reader library names the previous full scan, or scan 1 when there is
  none; the level rule cleared that only on a run without MS1, so a run opening with a full scan
  linked every SRM spectrum to it. Declared as `thermo:invalid-precursor-reference-dropped`;
  PXD057269 `LD401_001fmol_r1` (SRM only) is byte-identical.
- 🚨 **`SciexGlue` ABI 3 → 4** (`SpectrumDataV3`, `DataFreeV3`): the glue hands Clearcore2's
  intensities over as the doubles they are, and the native SciEX lane narrows them to float32 itself
  and counts what that rounds — declared as `intensity-f32-rounding`, counted in the `fidelity`
  block (a finite value beyond the float32 range is clamped there, `sciex:clamp-intensity-to-f32`).
  Through ABI 3 the glue narrowed them before anything could count them. Rebuild the glue
  (`dotnet build -c Release` in `glue/sciex`) with the binary. **Not compiled or run on Windows
  yet**; macOS and Linux builds are unaffected (the lane is Windows-only; the narrowing is tested
  on every host).
- The direct mzML → mzML lane reads a source's spectrum arrays lazily and lets mzdata's writer
  copy a zlib payload through instead of inflating and deflating it again: 2013_30_Amrutha (182 MB)
  12.4 s → 4.1 s, Waters QC01 (86 MB) 19.8 s → 3.3 s. **Output change:** a zlib array's `<binary>`
  is now the source's own stream (its `encodedLength`, and with it the offsets and the checksum,
  follow); every decoded value and all other text are identical (checked on both files). Arrays in
  another compression, and the chromatograms, are written as before.

## [0.19.4] — 2026-12-04

- A scan that states no start time is stored with a null `scan_start_time` instead of mzdata's
  default 0 (owner decision; BACKLOG D14). An mzML or imzML scan without `MS:1000016` is found in
  the source's text (one extra pass, only once a scan with time 0 turns up); a `scan start time` of
  0 the source writes itself stays 0. A spectrum's `time` is the earliest time its scans state
  (spectra.md: the minimum), null when none does or the spectrum has no scan — through 0.19 it was
  the first scan's, 0 without one. Agilent
  scans MHDAC gives no retention time are null too (were 0). ProteoWizard's `combineIMS` mzMLs
  state the time on the first of each spectrum's 25 scans only, so the other 24 were stored at 0
  (`spectrum_time_from_scans`); an imzML usually states no time at all, so every `time` and
  `scan_start_time` of its archive is now null. Vendor lanes, whose readers give every scan its
  time, write the same archives as before. Wavelength spectra and chromatograms are unchanged.
- The synthesized TIC and base-peak chromatograms leave out an MS1 spectrum without a time, where
  it sat at 0; the direct mzML export's summed pair does the same.
- `--rt` leaves out a spectrum whose `time` is null, whatever the window, and warns with the count.
- The archive reader returns a null `scan_start_time` as no time, so the mzML export of a new
  archive states no `scan start time` there; an archive written through 0.19 (0 stored) reads and
  exports as before. The imaging marker's `provenance.time` for a partly timed run reads
  `stated on N of M spectra; the others are stored without a time (null)`.

## [0.19.3] — 2026-12-03

- Embedded vendor files are listed with entity type `proprietary` (entity-types.md) instead of
  `vendor`; embedded images with `other` instead of `image` (Draft 6 defines no image type). Archives
  with the old values are read as before.
- Custom software stated without a name (`MS:1000799` with no value, e.g. imzML's `TMC`,
  `imzMLConverter`) carries the software's id as its name (software.md).
- Validator corpus census 2026-12-03 (`HANDOFF-corpus-census-converter.md`):
  - Every chromatogram row is typed (`chromatogram_must`, now checked per row; six corpus archives
    failed). An untyped device trace is typed by its unit, else its name (`LoadingPump_Pressure`,
    `NC_Pump_Flow` → pressure / flow rate chromatogram); one that stays untyped (solvent composition,
    pump displacement/volume/setpoint, valve angle — no PSI-MS term) is kept in the new proprietary
    member `vendor_device_traces.parquet` instead of the chromatogram facets, declared
    `chromatogram-untyped-to-proprietary`. `--to mzml` from the archive writes those traces back as
    `chromatogram` (`MS:1000625`) chromatograms, after the archive's own.
  - A precursor outside the archive gets the MS level its mzML states (ProteoWizard's `ms level`
    userParam in the isolation window; an SPS MS3's notches are level 2, its MS1 precursor level 1),
    where "one below the spectrum's" was ambiguous (`precursor_ms_level_when_unlinked`); the archive
    reader puts it back, so the mzML export states it.
  - A scan's `spectrumRef` to a spectrum outside the source is written as a USI,
    `mzspec:USI000000:<source file>:nativeId:1,229` (`external_spectrum_usi`), declared
    `mzml:external-spectrum-reference-as-usi`.
  - The obsolete PSI-MS terms `linear` (MS:1000095), `full scan` (MS:1000498) and `wavelength`
    (MS:1000843), which have no replacement, are written as user parameters with their name, value
    and unit (`cv_terms_exist`), in every table and index block, declared
    `obsolete-term-as-user-parameter:<accession>`.
  - Review of the above: trace typing by whole words with valve/angle/position/setpoint/composition
    and `%` blocking it, every bracketed unit checked; the device-trace member keeps empty traces,
    traces sharing an id, array parameters and processing, polarity, MS level, the time type and
    64-bit integers exactly, and `--rt` cuts it as it cuts chromatograms; a chromatogram type mzdata
    does not name (MS:1000810) fills the type column; an untyped chromatogram with a precursor is
    typed SRM/SIM (`chromatogram-type-from-selections`). The precursor level is read from the
    isolation window's `ms level` (any number form, no XML pre-scan) and written back on export.
    USIs follow the source file's native-id format; a reference that cannot become one is kept;
    `sourceFileRef` + `externalSpectrumID` are read and, on export, written.
- Thermo: a scan whose `Master Scan Number` trailer is 0 no longer names scan 1 as its parent.
  thermorawfilereader takes a stated 0 as index 0 (it searches for the previous lower-level scan only
  when the trailer is missing), so every MS2 of the Thermo DIA runs PXD076001 `Astral-3_24_…-1A` and
  PXD079445 `240617_SAR186_A1_EVs` was linked to spectrum 0 (validator `precursor_parent_fan_in`).
  The reference is now null, declared as `thermo:invalid-precursor-reference-dropped`; DDA links,
  which come from a missing trailer or a positive one, are unchanged.
- The `.mzpeak` → `.mzpeak` lane (USER_MANUAL §4.5, §4.6):
  - `--keep-aux GLOB` (repeatable) keeps only the auxiliary members a glob matches, the counterpart
    of `--drop-aux`; the spectrum and chromatogram facets always stay, and a member both name is
    dropped.
  - `--add-file PATH[=NAME]` (repeatable) streams a file in as a stored member (default name: its
    base name at the root), index entry `other`/`other` with its SHA-512 and no parameters. Refused
    on a signed archive, over a member that stays (drop it in the same run to replace it), and
    under the index's, a core facet's or the provenance table's name, or a name that is absolute,
    holds `..`, a backslash or an empty segment.
  - `--extract GLOB` (repeatable) with `--extract-dir DIR` (default `.`) writes matching members out,
    each checked against its index SHA-512 through a temporary file, refusing names that leave DIR
    (zip slip) and existing files without `--force`; `--extract-mzqc` takes the same path.
  - `--mz MIN-MAX` / `--mz LEVEL:MIN-MAX` keeps only the points of each spectrum in its MS level's
    m/z range, in `spectra_data` and `spectra_peaks`, point and chunked layouts. Chunks the range
    crosses are re-encoded with their own encoding (numpress-linear with the chunk's own fixed
    point): every kept m/z decodes bit for bit as before, every per-point array (intensity, ion
    mobility) is cut in lockstep. The point counts, TIC, base peak and observed m/z range of each
    changed spectrum are recomputed; spectra left without points stay. Declared as
    `mz-range-filter` in `transformations` and in the `filter` block's `mz`; the `fidelity` block and
    `imaging.mz_range` are left out, as for a spectrum filter. The chromatograms and an embedded
    mzQC are kept as they are, with a warning that they describe the unfiltered spectra.
  - Review hardening (Codex, Kimi, Vibe): `--extract` writes through exclusively created random
    temporaries, checks every target in a preflight (links below DIR, case- and
    normalisation-insensitive collisions, file/directory conflicts, unmatched globs, duplicate ZIP or
    index names, missing checksums) before creating anything, and refuses Windows device names and
    `:`. `--mz` decides on the m/z the reader returns (zero-run markers reconstructed, 32-bit values,
    grids), cuts only the spectra `--rt` / `--ms-level` keep, re-encodes cuts that start or end on a
    marker, keeps a numpress fallback within the source chunk's bound or refuses, takes the summaries
    of a spectrum whose profile is cut away from its peaks, cuts SLOF/PIC and alternate intensity
    columns, and is refused without `-o` or (from a config file too) on the mzML export;
    `--mz -500` and scientific bounds parse.

## [0.19.2] — 2026-12-02

mzQC embedding (handoff from FASTag):

- `--mzqc FILE` embeds an mzQC 1.x quality-control file as the archive member `run.mzQC`, in the
  layout FASTag writes: at the root, stored, its index entry `other`/`other` with the format
  parameter `MS:1003160` (mzQC format) and its SHA-512. Every lane that writes an `.mzpeak`; on a
  `.mzpeak` input it writes a new archive with the member added (the input is never changed; a
  signed archive, or one that already holds an mzQC, is refused). The file must be JSON with an
  `mzQC.version` of 1.x. Archives written without `--mzqc` are unchanged.
- `--extract-mzqc FILE` writes the mzQC embedded in a `.mzpeak` input after checking its SHA-512;
  inspecting an archive lists its `other` members with their format parameter.
- The SDRF member is listed with entity type `other` (data kind `sdrf`), as the mzPeak 0.9
  data-kinds table pairs them, instead of `sample-metadata` (which drew the validator's
  `entity_kind_prefix` warning and the reader's "Found entity type" warning). Archives with the old
  value are still read and carried as they are.

Draft 6 SHOULD gaps left after #3 (#4):

- Parameter names are written as the vocabulary names the accession (`Thermo RAW format`, not the
  input's `Thermo RAW file`; `pixel size (x)`), in the index metadata and every `parameters` column.
  Instrument models keep the input's name: there a disagreeing name usually means a wrong accession.
- An mzML or imzML input that lists the files it was made from is listed after them, with its
  SHA-1 and file format; the default source file stays the raw file.
- A precursor row whose spectrum is not in the archive states `ms_level` (the spectrum's level
  minus 1, at least 1) when that is unambiguous.
- The default source file states the nativeID format when the input states none and every
  spectrum id follows one; a source file without a checksum that lies beside the input gets its SHA-1.
- Spectra centroided in m/z whose peaks carry an ion mobility array state `MS:1003440` (ion
  mobility profile frame) unless the input states a representation.

## [0.19.1] — 2026-12-02

- Smaller archives, lossless: the peaks facet's delta m/z column is byte-stream split instead of a
  dictionary that overflowed to PLAIN (LTQ XL centroids: m/z 23.5 → 18.4 MB), and the Thermo
  `vendor_status_log` stores position delta-packed and rt and values byte-stream split (2.44 → 1.19 MB).
  Values unchanged. LTQ XL archive 79 % → 71 % of the RAW; all 12 Thermo runs of the corpus 0.500 → 0.498.
- `--intensity-rel-error` also accepts Thermo `.raw` input (was mzML only); opt-in and declared, as before.

## [0.19.0] — 2026-12-02

Release of the 0.19.0 candidates below (rc.1 to rc.13, mzPeak 0.9 Draft 6), with the remaining
Draft 6 conformance fixes (#3):

- Instrument configurations and processing methods write `software_id` (was `software_reference`;
  archives with the old key still read). The vendored schema copies, the filter lane and the corpus
  tools follow.
- The `chromatogram_type` and wavelength `spectrum_type` terms are no longer repeated in `parameters`.
- Lowest and highest observed ion mobility are written as `MS:1003437` / `MS:1003438` (were the ion
  mobility frame terms `MS:1003439` / `MS:1003440`), in the spectrum columns and the Waters lane.
- `wavelength_spectra_metadata_scans` no longer carries the always-null `ion_mobility_value`,
  `ion_mobility_type` and `spectrum_reference` columns, which Draft 6 does not define for it.
- Every spectrum type in the `spectrum_type` column (SRM, constant neutral loss, the generic mass
  spectrum, not only MS1/MSn) stays out of `parameters`. A source-stated observed wavelength range is
  written to the wavelength range columns, where it wins over the computed range, and no longer also
  to `parameters`; the mzML export writes it back where it differs from the array's extent.
- A spectrum precursor whose activation states nothing at all (a Thermo TSQ SRM filter without
  `@cid`, a null group in an older archive) now gets MS:1000044 `dissociation method`, as one that
  states something but no method already did: Draft 6 requires a dissociation method on every
  spectrum precursor. Chromatogram precursors are unchanged.
- The CI and the independent Draft 6 checker test against the specification at `cf1db41` (was
  `d62f97c`); the unit tests find the built binary under newer cargo's build directory layout.

## [0.19.0-rc.13] — 2026-11-29

- Updated both Thermo RAW readers to wrapper 0.8.2. Its rebuilt native reader keeps the full trailer label when no colon ends it, no longer fails on supplemental activation without an earlier reaction, and reports non-positive resolution as missing. [Upstream fixes](https://github.com/mobiusklein/thermorawfilereader.rs/compare/6c0c7e22bcd1d17c3f787016881c8783861c68be...8f86f27b616d67ee4bac2b0736fe8a9fcb377725)
- Took the upstream mzdata Thermo trailer fix: values are trimmed, blank values are skipped and zero sentinels such as `0.00` are compared numerically. [mzdata patch](vendor/mzdata/MZPEAK-PATCH.md)
- Refreshed the standalone reference lock (`ipnet` 2.12.3).

## [0.19.0-rc.12] — 2026-11-28

- Updated both Thermo RAW readers to the same 0.8.1 wrapper and the Bruker and Waters native SDK loader to libloading 0.9.1. Refreshed the converter and standalone reference lockfiles on Rust 1.88. The dependency review compares all direct versions with 0.18.0, RC11 and current upstream releases. [Dependency review](docs/DEPENDENCY-REVIEW.md)
- Added a validation pass against the October 2026 Units of Measurement ontology alongside the vocabulary version declared in the archive.

## [0.19.0-rc.11] — 2026-11-28

This release candidate targets [mzPeak 0.9 Draft 6](https://github.com/HUPO-PSI/mzPeak-specification/tree/d62f97c11f49eb1841149f390c56d49324c3e5d4).
The on-disk format version stays at `0.9.0`.

- Refreshed the HUPO-PSI Rust reader/writer, mzdata, Thermo RAW bindings, ZIP and
  compression dependencies. The updated mzdata source restores product isolation and accepts
  historical imzML sidecars with implicit provenance. [Dependency review](docs/DEPENDENCY-REVIEW.md)
- imzML import checks conflicting pixel-size units against the pixel count and physical extent,
  checks both axes when deriving a square pixel from one measurement, and preserves metre-scale
  geometry in both mzPeak and mzML. Rescaling and unresolved source labels are recorded.
- Mass spectra, wavelength spectra and chromatograms use null entity processing IDs when they
  inherit the run default. mzML export restores explicit processing references on entities
  and arrays, including centroid arrays. Literal mzML annotations with the same names as historical
  processing markers retain their names and values. Rewrites also normalize view-encoded and
  dictionary-encoded processing IDs. The independent checker tests reference inheritance and all
  six imaging profile validation rules.
- Restored calibrated Bruker TIMS isolation-window bounds after the upstream field change.
  Foreign time-series exports retain the canonical hertz and dalton unit accessions.
- Added an opt-in intensity rounding step for direct mzML or mzML.gz conversion, together with
  regression tests and the historical benchmark tables. The release includes a manifest and replay
  runner for the 20 examples in the earlier converter checkout. [Local examples](docs/LOCAL-EXAMPLES.md)
- Archive rewrites preserve a signed provenance table only when its signed members survive
  unchanged. [Reference library and verification scope](docs/REFERENCE-VENDOR.md)
- Contact names and affiliations use the dedicated Draft 6 fields. Archive export restores them, and historical rewrites reject conflicting duplicate values. Recoverable damaged chromatograms retain coisolated ion metadata from the readable records.
- Whole mzML exports fetch metadata for up to 512 nearby spectrum IDs at once, preserving scan, precursor and selected-ion association. A read-ahead error falls back to per-spectrum reads.
- Coisolated selected ions retain their individual measurements and their association with the relevant precursor. Explicitly measured zero peak intensities survive a spectrum mzML round trip.
- Scan and selected-ion tables accept FAIMS voltage ramp endpoints and preserve unfamiliar scalar mobility accessions.
- Signal footers identify the entity index and the sorted coordinate. Encoders derive
  chunk boundaries from decoded coordinates, retain array lengths and store unequal-length
  arrays as auxiliary data.
- Run metadata uses the Draft 6 instrument reference and one-based processing and component
  orders. Conversions and filters record processing history. Spectrum metadata carries
  ancestral precursor selections for multistage fragmentation.
- Archive reads and rewrites discover standard facets through the manifest and signal
  axes through the array index. Filters handle optional facets and update imaging declarations.
- Parquet 60.2 supplies page indexes for repeated columns containing only null values.
  ZIP finalization errors reach the CLI before it replaces the destination file.
- The offline Draft 6 checker accepts a local copy of the pinned specification. The CI
  workflow exercises chunk, point and imaging output. See the [test results](docs/DRAFT6-RESULTS.md).
- Historical SCIEX square-root grids can be recovered when conversion provenance and
  both stored endpoints establish a missing scale. Rewrites record the repair.
  Ordinary linear and square-root grid rewrites now also derive stored bounds from the encoded indices.
  Range queries account for rounded grid bounds, and Numpress linear falls back to basic encoding for singleton chunks.
- mzML exports preserve product isolation and multistage precursor metadata, wavelength
  array lengths, auxiliary array contents, and indexed mzML offsets and checksums.
  Thermo FAIMS scans carry the correct PSI-MS accession for compensation voltage.
- mzML import and export preserve instrument scan-settings links and run parameters.
  Historical scan-settings records, software names and hardware classifications are
  normalized on rewrite. Unpromoted list-valued parameters retain their JSON values.
  Spectrum precursors with unspecified activation methods use the generic dissociation term.
  The mzML export retains multiple stated dissociation methods.
- The offline checker evaluates mandatory file metadata mappings against pinned
  vocabularies. Its optional `--deep-signal` pass decodes chunk arrays and checks
  parallel lengths, entity totals and calibrated grid endpoints.


**Output change (Bruker `.d` grids, every archive's `cv_list`).** The timsTOF grid models are
written under their PSI-MS terms: `MS:1004031` (m/z, `[c0, c1*, c2, c3, c4, a, b]`) and `MS:1004030`
(1/K0, `[c6, c7, b, a]`), both first in PSI-MS 4.2.10. The coefficient order is the one 0.18.0
already wrote, so only the accession changes. Through 0.18.0 the archives carried the placeholders
`MS:9999002`/`MS:9999001`, which no PSI-MS release defines; they still decode, to the same model.
`cv_list` declares PSI-MS 4.2.18 (the release checked) instead of mzdata's embedded 4.1.258, so the
grid terms resolve against the declared release; later embedded releases still win.

## [0.18.0] — 2026-10-10

**Output change (Thermo `.raw`).** A Thermo profile scan that stores the instrument's centroid list
(FT and Astral scans: RawFileReader's centroid stream) is written with it by default: the profile
in `spectra_data`, the centroids in `spectra_peaks`, `number_of_data_points` and `number_of_peaks`
both filled — the Shimadzu `.lcd` precedent for `--representation both`. Through 0.17.2 a Thermo
archive held the profile only. `--representation centroid` stores the centroids alone,
`--representation profile` restores the old output. Requested by the ODIA-V3 trace extractor.

**Output change (every archive).** Signal row groups hold whole spectra (chromatograms), and the
index says so per facet in a new `row_groups` block (`"spectrum-aligned"`), checked on the written
facets from their row-group statistics. Through 0.17.2 a row group could end inside a spectrum (at
the row cap, at the byte cap for a spectrum larger than a group, and anywhere in the filter lane's
rewrites); readers had to look for a carried-over spectrum.

### Added

- `--representation` on Thermo `.raw` (mzPeak output): the vendor's centroid list beside the
  profile (`both`, default), instead of it (`centroid`), or not at all (`profile`). Declared as
  `vendor-centroids` / `vendor-centroids:profile-dropped` in `transformations` and as MS:1000035
  `peak picking` in the conversion's processing method. A profile scan with no centroid list (an
  ion-trap scan) keeps its profile, with a warning.
- `--representation-levels LEVELS` (config `representation_levels`): the MS levels
  `--representation` applies to, every other level reading `both`. Per spectrum on the Thermo and
  Shimadzu readers; the BAF reader ignores it with a warning.
- `--row-group-rows N` and `--row-group-mb MIB`, the CLI spelling of `MZPC_ROW_GROUP_ROWS` /
  `MZPC_ROW_GROUP_MB`. `MZPC_ROW_GROUP_ROWS` now sets the row cap of every spectrum signal facet,
  not only on the timsTOF ims-compact lane.
- The `row_groups` index block (USER_MANUAL §7, *Row groups*).

### Measured (Orbitrap Astral, 15 min DIA, ProteoBench `LFQ_Astral_DIA_15min_50ng_Human_01.raw`)

- Default (`both`): 1.344 GB, against 1.294 GB from 0.17.2; the 2,928 MS1 spectra now carry their
  vendor centroids in `spectra_peaks` beside the profile.
- `--representation centroid --representation-levels 1`: 1.090 GB; MS1 as centroids only, MS2
  unchanged. 4 min 05 s on ibminode06, as the default conversion.
- Size cost of smaller row groups: `--row-group-mb 2` cuts `spectra_peaks` into 694 row groups
  instead of 29 for +0.37 % (+3.9 MB) on that facet.

### Changed

- The row-group cutter (vendored writer, `row_group.rs`) closes a group only between two entries;
  an entry larger than a group gets a group of its own. The writers it feeds no longer cut by rows
  themselves (`unbounded_rows`).

## [0.17.2] — 2026-10-02

**Output change (timsTOF archives).** The sentence `vendor_mz_calibration.model_type_1_verified` in
the index of a native timsTOF archive names the two public files the ModelType-1 m/z model is
verified on: `1e-9 ppm vs Bruker timsdata SDK on a C2 != 0, C4 != 0 file (mzdata diaPASEF.d,
2026-09-22); 1e-7 ppm on PXD059079 2485 (C2 = C4 = 0)`. Releases 0.13.0 to 0.17.1 wrote a longer
sentence; an archive written by one of them keeps it until it is converted again. Nothing else in an
archive changes but the converter's version string.

**Repository.** The history of this repository was rewritten and the repository republished on
2026-10-02. The tags v0.9.5 and later and the commits under them have new ids (v0.9.4 and earlier
are unchanged), so commit ids quoted in older entries of this file predate the rewrite; pull-request
and issue numbers start again; the binaries of 0.13.0 to 0.17.1 are no longer offered. At the tags
v0.9.7 to v0.17.1 `cargo test` does not compile, because one unit test includes a fixture that is no
longer part of the history; `cargo build` is unaffected. A clone or a Homebrew tap of the earlier
repository cannot be updated: clone again, or `brew untap okohlbacher/mzpeak` and tap again as the
README describes.

### Removed

- The unit test `quadratic_branch_matches_the_sdk_goldens` and its fixture. The quadratic branch of
  the ModelType-1 model stays covered by the SDK goldens of the public mzdata `diaPASEF.d` (`C2 !=
  0`, `C4 != 0`), the linear case by those of PXD059079 2485, ModelType 2 by the OpenTIMS `test.d`
  goldens.

## [0.17.1] — 2026-10-02

**Output change (imaging marker).** `metadata.imaging.mz_range` is the object
`{"min": …, "max": …}` over the run's positioned MS1 spectra — the spectra written with a pixel
position that the archive holds at `ms_level` 1 — and is absent when there are none. 0.17.0 wrote
the array `[min, max]` over every spectrum of the run. The owner's draft imaging profile
(HUPO-PSI/mzPeak-specification#25) defines the key as that object over the MS1 spectra, and its
JSON schema rejected 0.17.0's array on all eight imaging archives of the example corpus, on this
key alone. The one reader of the key found, mzPeakExplorer, expects the object and read 0.17.0's
array as absent; mzPeakValidator does not check the key. The numbers are still the range of the
**stored** m/z arrays (owner decision D10; the profile's text gains the word). Affected: archives
of the imzML and mzML-with-positions lanes written by 0.17.0. Rebuild them from the source to get
the object: the `.mzpeak` → `.mzpeak` rewrite does not reshape the array, whose numbers are over
every spectrum, and leaves the key out. Nothing else in a converted archive changes but the
converter's version string.

### Changed

- **`metadata.imaging.mz_range`: an object, over the positioned MS1 spectra.**
  `{"min": …, "max": …}` (`imaging::StoredRange::json`) in place of `[min, max]`. The range takes
  a spectrum when it is written with a pixel position and the archive holds it at `ms_level` 1,
  and is read after the imzML rule that writes an `MS1 spectrum` stating `ms level` 0 at level 1
  (`imzml:ms-level-0-as-1`, D6): those spectra are MS1 as written and count. Four of the corpus's
  eight imzML units state level 0 on every spectrum (the two ms-imaging.org examples, the DESI
  section, the GBM section); taken by the stated level they would have lost the key. "MS1" is the
  `ms_level` column, not `spectrum_type`. Not counted: an MSn pixel; a spectrum the archive holds
  at level 0 — one the source gives neither a type nor a level (the writer still defaults its
  `spectrum_type` to `MS:1000579`), and any spectrum stating level 0 or none on the lane of an
  mzML stating positions, which has no level-0 rule; and a spectrum written without a position,
  one that states none or whose position was not a pixel index and was removed (0.17.0 counted
  it: an MS1 spectrum at `position x` 0 widened the range).
  The key is absent when no positioned MS1 spectrum holds a finite m/z (a run of MS2 pixels is
  an imaging archive without `mz_range`). Per spectrum the rule is 0.17.0's: the m/z the writer
  keeps, the zero-run mask's own choice where it applies. `shared_mz_axis` is still every
  spectrum against the first.
- **An imaging archive written without `mz_range` says why.** The conversion warns that no
  positioned spectrum written at `ms_level` 1 holds an m/z, with the number of positioned spectra
  it wrote at level 0. An mzML stating positions whose spectra are typed `MS1 spectrum` at
  `ms level` 0 (or state none) is the case that needs the line: 0.17.0 wrote its `mz_range`, and
  taken by `ms_level` the key is gone.
- **The `.mzpeak` → `.mzpeak` rewrite does not carry an `mz_range` that is not its archive's.**
  It copied the marker as found: an `--ms-level 2` output kept the MS1 range of spectra it no
  longer held, and a rewritten 0.17.0 archive kept the array under a 0.17.1 software entry. The
  key is now left out, listed as `imaging.mz_range` under `filter.dropped_index_blocks` and
  warned about, when `--rt` or `--ms-level` removed spectra (also where every MS1 pixel was kept:
  the range is not recomputed) and when it is not an object. A rewrite that keeps every spectrum
  carries the object unchanged.
- **Measured on the corpus's eight imzML units** (0.17.1 against the 0.17.0 archives, same
  command lines): every spectrum of all eight is a positioned MS1 spectrum as written, so the two
  numbers of each `mz_range` are the ones 0.17.0 wrote (bladder
  `{"min": 400.00003, "max": 999.99868}`). The index differs in `mz_range` (14 bytes), the
  converter's version string and the checksums of the five Parquet members whose footer carries
  that string, each of which differs in that one byte; the spectrum signal facets
  (`spectra_data`, `spectra_peaks`) and the embedded images are byte-identical, and every Parquet
  member has its row count. Each new `metadata.imaging` block validates against the profile's
  schema (`jsonschema`, draft 7): 0 errors, where each 0.17.0 block had the one on `mz_range`.
- Tests: an MS2 pixel holding the run's smallest or largest m/z does not widen the range, on the
  imzML lane and on an mzML stating positions; a run of MS2 pixels writes no `mz_range`; the Thyra
  fixtures (level 0, typed MS1) keep theirs; the key against the profile's schema fragment (object,
  `min` and `max` required, numbers), checked by hand; an MS1 spectrum whose position was removed
  does not widen the range, on both lanes, and gives a run of MS2 pixels no range; an mzML stating
  positions with its MS1 spectra at level 0 writes no range and the log line; the rewrite keeps
  the object when it keeps every spectrum, and leaves it out, listed, under `--ms-level 2` and
  for a 0.17.0 array. Each fails on 0.17.0.
- USER_MANUAL §8 and BACKLOG.md state the object and its scope; the backlog's open question for
  the profile ("source or stored arrays") is settled: stored.

### Fixed

- **The `.mzpeak` → `.mzpeak` rewrite carries the index's numbers exactly.** The lane parses the
  index and writes it again, and `serde_json`'s default parser can return the double one unit in the
  last place beside the one a decimal names. A rewrite that kept every spectrum of the bladder
  archive turned `mz_range.max` 999.9986769379625 into 999.9986769379624, below the archive's
  largest stored m/z; of 20,000 random doubles put into an index block, a rewrite by 0.17.0 changed
  3,000, and changes none now. `serde_json` is built with `float_roundtrip`, which applies to every
  index the converter parses. Since the lane exists. Tests: the rewrite carries 999.9986769379625 as
  written (fails with the feature off); a filter that removes no spectrum keeps `mz_range`,
  `--ms-level 1` on a run with MS2 pixels drops it; a pixel whose `position z` alone was removed
  still counts.

## [0.17.0] — 2026-10-02

**Fixes from the adversarial review of 2026-09-30.** Imaging input keeps its imaging on every lane,
pixel positions are checked before they are written, the Waters grid fit refuses rather than
guesses, Bruker MALDI trusts a FlexImaging `.mis` only when the regions map onto it, vendor SQLite
reads roll a hot journal back in a copy, and an empty chunked facet is a chunked facet. Archives
with imaging, empty chunked facets or a native Shimadzu model term change; rebuilding from the raw
file applies the fixes (the `.mzpeak` → `.mzpeak` filter keeps member schemas as they are).

**Output change (mzML).** Every mzML the tool writes records its conversion as the default
processing of both lists, which mzML 1.1 requires and stock OpenMS 3.5.0 needs to read the file — it
refused every export of a raw file or an archive through 0.16.0. A timsTOF `.d` → mzML writes its
diaPASEF window limits in order and on the vendor mobility model, and, where its m/z calibration is
ModelType 2, its m/z on timsrust's chord instead of an order of magnitude low; an archive → mzML
carries each peak's mobility. **Output change (Bruker TDF, `--no-ims-compact`).** The window
limits and the scan and precursor 1/K0 params move by at most 3 ulp, onto the exact values of the
arrays (PXD059079 2485.d: 49,126 of 79,885 values move).

**Output change (mzML export of an archive).** An archive's export states each precursor's
dissociation method and collision energy, each chromatogram precursor's isolation window, each
chromatogram's polarity, and 1/K0 under its PSI-MS name once per element, as the direct export of
the source does. Summed TIC and base-peak chromatograms are in time order on every mzML lane. These
apply to existing archives. **Output change (Bruker TDF, ims-compact and `--bruker-sdk`).** Each
frame's scan stores its ion injection time and the acquisition m/z range; rebuild an archive to gain
them.

**Output change (signal facets).** A signal facet's row groups end at 48 MiB of Arrow buffers as
well as at their row cap (`MZPC_ROW_GROUP_MB`), and a chunk's m/z bounds are byte-stream-split with
the dictionary off. The values are unchanged; the row-group boundaries and the bytes are not.
Against 0.16.0, content identical: a Lumos centroid peak facet −1.1 % (1 → 4 row groups), MFA381's
−1.8 %, PXD059079 2485's grid facet −0.6 %, a Thermo profile facet −0.4 %, QC01's centroid facet
+0.06 %; point-layout facets are byte-identical. **Output change (`.mzpeak` → `.mzpeak` filter).** A
filtered archive numbers the spectra it keeps 0..n-1, which reverses 0.5.0's "index-stable — spectra
are never renumbered". Its rewritten facets keep the source's column encodings and Parquet layout —
but for the chunk bounds (`*_chunk_start`/`_end`) of a source written by 0.16.0 or earlier, which
are re-encoded the converter's way (byte-stream split, dictionary off; the corpus Lumos peak facet
−0.98 % against its source, where followed it grew 1.19 %; a 0.16.0 QC01 archive, whose bounds
repeat, +0.07 %, both below the source; owner decision D16) — and `--rt` cuts chromatograms stored
with float32 times.

**Imaging follow-ups** (HUPO-PSI/mzPeak-specification#23, the issue author's five pixel-size test
files, the Open Questions doc). A confirmed single pixel size is written for both axes, the `.ibd`
is hashed against its stated checksum, the obsolete integer type terms no longer crash the
converter, Bruker's beam-size fallback reads the table that holds it, and the `--image` affine maps
extents. **New, opt-in:** `--keep-zero-runs`, and `--lossless` — a bit-exact archive or none.
**Every archive gains a `fidelity` index block** stating source and stored point counts, numeric
types, and the measured m/z error of each lossy transform. Default signal output was unchanged by
these; the decisions of 2026-10-01 below change it.

**Found by rebuilding and auditing the corpus with a release candidate** (200 units, every finding
reproduced independently). **Output change (mzML export).** An export states the run — its id,
start time, default source file — and an archive's export the instrument, software, processing,
sample and source-file lists the archive holds (it wrote an empty configuration and its own software
only). No export states a polarity, start time, injection time, collision energy or peak intensity
that nobody stated, zero-length arrays load in OpenMS, and an mzML → mzML conversion keeps every
array of a spectrum. **Output change (archives).** A start time without a zone is kept as an
`acquisition_time` block, a device trace keeps its unit, a Thermo SRM spectrum no longer names
itself as its precursor spectrum, and every value change is declared where the `fidelity` block
reports it (`delta-ulp`, `intensity-f32-rounding`, `intensity-type-narrowing`,
`bruker:out-of-window-points-dropped`). timsTOF window limits equal the mobility grid's values.
**Native SciEX runs with empty spectra convert again** (they aborted since 0.14.0).

**Decided on 2026-10-01** (the imaging plan's §10–§11, after the second corpus audit and
HUPO-PSI/mzPeak-specification#23): the default output is exact wherever an exact encoding is as
small, lossy only where it saves bytes; a questionable source is corrected when the file proves
it, declared, and refused only when the data could be the wrong data. The paragraphs below are
the output changes those decisions make; the entries under Added, Changed and Fixed carry them.

**Output change (the default m/z encoding).** Through 0.16.0 every chunked facet stored m/z with the
lossy numpress-linear codec, exact delta chunks only under `--no-numpress`. The converter now
decides from a sample of the run (exact where it costs nothing, D1/D13): delta without a trial when
every sampled m/z is a 32-bit float value — such values come back exactly whatever their spacing,
and delta was smaller than numpress on every such file measured — else the sample is written both
ways and the smaller arm kept, exact on a tie. With defaults against rc.2: QC01 −21.9 % (50.9 → 39.8
MB), SZB8102938 −16.9 %, PXD009465 t04176 −11.9 %, Example_Continuous −9.3 % (its zero runs now
kept, below), ltpmsi-chilli −38.1 %, the decoded m/z bit-equal to the source; numpress-linear stays
on the Bruker microTOF neg_01_Fistax run (delta would be 2.1× its size) and on the PXD001283 bladder
imzML (3.6×), both unchanged. The `encoding_prescan` index block states the sample, the bytes per
arm and the basis; `transformations` and `fidelity` name only what was written — `numpress-linear`
with its bound where the codec was kept, `delta-ulp` where delta chunks are at risk on 64-bit
values, nothing where delta is exact. A facet whose 64-bit arrays hold 32-bit values (QC01, t04176)
no longer declares `delta-ulp` from the declared type alone: the fidelity block records
`mz_values_32bit` per facet. Lanes with their own grids (timsTOF ims-compact, Shimadzu,
`--tof-grid`) are unchanged; `--no-numpress`, `--layout point` and `MZPC_ENCODING_PRESCAN=0` keep
their meaning. The trial writes its sample with the zero-run mask the run writes with.

**Output change (Bruker TSF).** The native TSF lane wrote numpress-linear m/z and embedded
`analysis.tsf_bin` — 24.2 MB of the 25.1 MB archive of the MSV000088438 MALDI run. It now stores
every frame's m/z exactly on every path (D9): delta chunks or the point layout, whichever the
sample shows smaller, never numpress-linear; the point layout under `MZPC_ENCODING_PRESCAN=0`, and
`--no-numpress` is inert there (a log line says so). The bin is dropped by default and the drop
recorded in `vendor_files` (`action: drop`, with its bytes); `--aux 'analysis.tsf_bin=embed'`
keeps it. The MALDI run: 25,107,530 → 884,464 B (−96.5 %) before its sequence image (below), point
layout, 74,188 m/z bit-equal to the lane's `--layout point` archive, `mz_error` empty. The
`--bruker-sdk` TSF route is unchanged.

**Output change (imaging).** A continuous-mode imzML (`IMS:1000030`) keeps its zero runs without
`--keep-zero-runs`, so every pixel decodes to the one m/z axis the file stores, and its marker
states `storage_mode`, `shared_mz_axis` and `mz_range` (D2, D10); an MS1-typed spectrum that
states `ms level` 0 is written at level 1 (D6); an `.ibd` that begins with another UUID than the
header states is refused unless `--force` (D7); a pixel-size unit the accession and the name
disagree on is read both ways and the reading the extent confirms is kept (D4); `--pixel-size`
fills a size the source settles none of (D3), and `metadata.imaging.pixel_size_source` says how
every size was settled; a Waters run writes its absolute position offset (A6); a Bruker MALDI run
converted beside its FlexImaging `.mis` embeds the sequence's photo, registered by its teach
points (D8). Imaging archives need a rebuild to carry these.

**Output change (mzML export).** An archive's 32- and 64-bit integer intensities — a spectrum's
and a chromatogram's — leave with every value, as 64-bit floats: OpenMS 3.5 refuses an
integer-encoded intensity array, and the reader's 32-bit peak list changed every integer above
2^24 (80,299,922 → 80,299,920). A spectrum's type term is written once per spectrum on both
routes, and the direct mzML/imzML → mzML lane reads the source's text once.

**Output change (intensity columns).** A facet's intensity column takes a type that holds every
type the sampled spectra show (D12), the peak facet's from the centroid spectra it stores, and an
array of another type after the sampled spectra is cast into the column in both layouts, clamped
at an integer column's range (through rc.2 the chunked layout spilled it and the point layout
stored nulls). Default flags: MFA381 −0.30 %, D2_Nat_2 −0.28 %, every decoded value equal.

**Output change (corpus harness).** The box's `--no-vendor` default reaches only units no
descriptor governs, and an archive stamped on another lane than its descriptor pins is stale.

### Added

- `metadata.imaging.pixel_count_source` (imaging profile, review B18): `declared` when the source
  stated the counts, `observed_max` when they were derived from or raised to the largest positions.
  Always `observed_max` on the Bruker MALDI and Waters lanes.
- `MZPC_ROW_GROUP_MB=<MiB>`: the byte cap of a signal-facet row group, in MiB of Arrow buffers
  (default 48, three quarters of the validator's 64 MiB `data_row_group_not_monolithic` threshold),
  read by the vendored writer and the filter lane. `MZPC_TIMING` also reports, at the end, the row
  groups and how many encode jobs ran at once, on average by wall clock and at most.
- **imzML: the `.ibd` is hashed against the checksum the header states.** Nothing checked it
  through 0.16.0: the stated value was copied into the archive whether or not the `.ibd` had it
  (HUPO-PSI/mzPeak-specification#23). The `.ibd` is now hashed in one streamed pass with the
  algorithm of each stated checksum (`IMS:1000090` MD5, `IMS:1000091` SHA-1, `IMS:1000092`
  SHA-256). `metadata.imaging.provenance.ibd_checksum` is `verified`, `mismatch`, `not stated`
  or `not checked`. On a mismatch the conversion goes on: the stated value stays in
  `file_description`, one warning names both hashes, `imzml:ibd-checksum-mismatch` is declared
  and `provenance.ibd_checksum_found` holds the hash found. The `.ibd` is listed in
  `source_files` with the SHA-1 it hashes to. The public chilli set is a real mismatch (states
  173bdf17…, hashes to 0cba4527…); the mouse bladder set and both imzML example files verify.
  One new dependency, `md-5`.
- **imzML/mzML imaging: `provenance.time` says whether the source states scan start times.**
  A source without `MS:1000016` is stored with time 0 on every spectrum, as before; the marker
  now says `not stated by the source; index is the source list order`, and `as stated`
  otherwise (a stated 0 included).
- **Test fixtures: Theodoros Visvikis's five pixel-size imzML files** (Thyra, MIT, M4i Maastricht
  University) under `tests/fixtures/imaging/thyra/`, with a test that converts each and compares
  `metadata.imaging.pixel_size_um` with his `pixel_size_expected.json`: 5 of 5 match (the area
  file had no `pixel_size_um` before).
- **Bruker MALDI: the acquisition region of each spectrum.** Every positioned frame's scan carries
  `MaldiFrameInfo.RegionNumber` as the scan parameter `acquisition region` (integer, no accession,
  no new column), on the TSF, TDF ims-compact and `--no-ims-compact` lanes;
  `bruker_maldi.regions` maps number to name. About 570 bytes per archive.
- **`--keep-zero-runs` stores every profile point** (config `keep_zero_runs`,
  `MZPC_KEEP_ZERO_RUNS=1`).
  - What was wrong: the writer's zero-run mask was hard-coded on for the mzML/imzML, `--tof-grid`,
    native vendor-reader and SCIEX grid lanes. Each spectrum kept a different subset of its m/z
    axis under its own numpress fixed points, so the pixels of a continuous-mode imzML decoded to
    different axes (`Example_Continuous`: 36,856 of 75,591 points stored, 9 decoded axes for 9
    pixels, m/z 171.33333 decoding to 8 values).
  - Now: with the flag no profile point is dropped and `zero-run-mask` is not declared
    (`Example_Continuous`: 75,591 of 75,591 points, one decoded axis). The default is unchanged
    for processed-mode input; a continuous-mode imzML keeps its zero runs without the flag
    (Changed, below).
  - Refused on `--agilent-grid`, whose reader drops the zero samples itself; inert with a warning
    on the timsTOF ims-compact lanes, the `.mzpeak` filter and the mzML export.
  - Cost on the HR2MSI bladder imzML (67,916,471 points): 193.6 MB against 173.8 MB (+11 %).
- **`--lossless`: a bit-exact archive, or no archive.** mzML and imzML inputs only.
  - Selects the point layout with zero runs kept and no numpress, m/z lattice or TOF grid, and
    writes a centroid spectrum's own arrays (the default lanes store 64-bit centroid intensities
    as float32, undeclared).
  - After writing, the two signal facets are read back. The conversion fails and writes nothing
    unless no signal transformation is declared (`fidelity::SIGNAL_TRANSFORMATIONS` plus the
    `grid-fit:` and `tof-grid:` prefixes), every point read is stored, both facets are in the
    point layout, `mz_error` is empty and no column is narrower than its source type.
  - Refused on every other lane (a Thermo `.raw` or TDF on the standard lane included), from the
    config file too, with `--layout chunked`, `--tof-grid auto|on`, `--agilent-grid` or an mzML
    output, and while `MZPC_MAX_SPECTRA` is set.
  - Measured: bladder 67,916,471 of 67,916,471 m/z and intensities equal to the `.ibd`, 409.8 MB
    (2.4× the default); `Example_Continuous` 233 kB against 238 kB by default (263 kB masked and
    numpress-encoded, as rc.2 wrote it), m/z kept as float32; a corpus Orbitrap mzML 456,131 of
    456,131 points bit-equal.
- **`metadata.fidelity` says by how much a conversion changed the signal.** `transformations`
  names what changed; the new index block gives the numbers, read back from the two signal facets
  at close.
  - Per facet: `layout`, `source_points` against `stored_points` (what the zero-run mask left
    out), `source_types` (the binary types an mzML or imzML declares) against `stored_types` (the
    column type, or `grid:<index type>` where the m/z are grid indices, as on every default
    timsTOF archive).
  - `mz_error`, one entry per m/z encoding that can move a value, each with `max_abs_error`,
    `max_rel_error_ppm` and a `basis`:
    - numpress-linear, a bound: per chunk 0.5/fixed point plus 4 ulp of its largest m/z, the fixed
      point read from the chunk's first 8 bytes. The bare 0.5/fixed point is exceeded by about
      1e-14 Da through f64 rounding; the recorded bound held on every archive decoded and is
      reached to 99.99 % on `Example_Continuous`.
    - delta, a bound: one unit in the last place of the largest m/z at risk, 2^-52 relative, with
      the count of chunks not exact by construction.
    - grid fits: their acceptance tolerance and the figure derived from it over the stored m/z
      range.
  - The `.mzpeak` filter carries the block unchanged, and drops it (listed under
    `filter.dropped_index_blocks`) when `--rt` or `--ms-level` removes spectra.
  - Cost: 0.03 s of a 4.4 s conversion on the bladder imzML. Default archives are otherwise
    unchanged.
- **`delta-ulp` in `transformations`.** A 64-bit m/z in a delta chunk whose last value is more
  than twice its first can come back one unit in the last place off, and `fidelity.mz_error` said
  so (`delta`) while `transformations` stayed empty. The entry is now declared, mirrored into the
  processing method and counted by `--lossless`, from the writer's own count of such chunk rows,
  by the rule the block applies when it reads them back, so the two cannot disagree (QC01
  `--no-numpress`: 4 of 43,332 chunks, bound 1.42e-14 Da). Not for a facet whose source m/z are
  all 32-bit values, which delta returns exactly.
- **`intensity-f32-rounding` and `intensity-type-narrowing` in `transformations`**, with the facet
  counts `intensity_values_rounded` and `intensity_values_narrowed` in `fidelity` and a warning
  that states them. A centroid spectrum reaches the peak facet through mzdata's float32 peak set,
  a `--tof-grid` grid row carries float32 intensities, and a facet has ONE intensity column,
  typed from the spectra the writer samples, into which an array of another type is cast. None
  of it was declared. The counts are taken as each spectrum is written, by the way it reaches the
  column and for the type the column has, and equal the number of stored intensities that differ
  from the file's (generated mzML, both layouts: 15,000 of 15,000 on 64-bit centroid intensities;
  6,000 of 12,000 where 32-bit spectra come first and 64-bit ones with a charge array follow;
  40,000 of 80,000 on profile spectra that turn from 32-bit to 64-bit). `intensity-type-narrowing`
  is the case of a file that mixes integer and float intensities after the sampled spectra: the
  column takes a type that holds every sampled type (Fixed, below: through rc.2 the first sampled
  spectrum's type won, and 40,000 of 80,000 floats of a generated file were stored as the int32
  maximum), so a later array of another type is cast into it, counted and declared.
  64-bit intensities that are all float32 values (every such file of the example corpus) declare
  nothing. `agilent:intensity-f32-rounding` keeps its name.
- **`bruker:out-of-window-points-dropped`.** `--no-ims-compact` on a diaPASEF run stores what
  mzdata's TDF reader hands over, one spectrum per isolation window, and the points of the TIMS
  scans outside every window were in no spectrum, undeclared, while `fidelity` read
  `source_points == stored_points`. The lane now counts each frame against `Frames.NumPeaks`,
  declares the entry, warns with the count and states the file's own count as `source_points`
  (2485.d, first 120 spectra: 667,268 of 677,882 points stored, 10,614 left out in 25 of 28
  frames). The `.d` → mzML export drops the same points and warns. A ddaPASEF run checked
  (PXD078573 9629.d) holds none and declares nothing.
- **`fidelity.mz_error` states what a TOF grid left**, not only the tolerance a fit is accepted
  within: `observed_max_rel_error_ppm` and `observed_max_abs_error`, measured over every gridded
  point while the archive is written (a SCIEX slice of 16.5 million points: 0.865 ppm of the
    5 ppm allowed).
- **`--pixel-size X[,Y]` (config `pixel_size`), owner decision D3.** An imaging run whose source
  settles no pixel size had no way to get one. The size (µm) is written into the grid
  (`IMS:1000046/47`, with `IMS:1000044/45` from the pixel counts) where the source settles none: an
  imzML/mzML header without a size or one the pixel-size rule drops, a Bruker MALDI `.d` without a
  `.mis` raster step or beam size, the missing axis of a Waters single row, or an existing `.mzpeak`
  archive (the rewrite lane: the archive gains the size, its data members untouched). A stated size
  that agrees (to 1e-6, any length unit) is kept; one that differs is an error naming both values —
  as is, on an axis stating no size, a stated max dimension that is not pixel count × supplied size
  (the evidence the rule settles a size by); `--force` on the command line writes the supplied size
  over it and recomputes the max dimension (a config file's `force: true` overwrites outputs only).
  Declared `imaging:pixel-size-user-supplied`, recorded in `imaging_pixel_size` (`stated`,
  `overridden`, `max_dimension` with the stated extent) and in `metadata.imaging`
  (`pixel_size_source: user_supplied`, `provenance.pixel_size`). Refused on an mzML output, the two
  `--bruker-sdk` lanes and `--agilent-grid` (no grid), a run or archive that is not imaging, and
  when malformed. Bladder imzML (260 × 134): `--pixel-size 10` adds 5,676 B of metadata to a
  174.4 MB archive, `spectra_data.parquet` identical.
- **`metadata.imaging.pixel_size_source`** (converter-defined, P4; proposed on
  HUPO-PSI/mzPeak-specification#25): `declared` | `unit_assumed` | `derived_from_area` |
  `user_supplied` | `derived_from_positions` (a Waters step fitted) | `derived_from_beam_size`
  (Bruker fallback) | `unknown` whenever the block states no `pixel_size_um` (a lone y, a Waters
  single row, a dropped size).
- **Waters imaging: `IMS:1000053/54` (absolute position offset, µm), owner decision A6.** The
  image's top-left corner on the stage, `(origin − step / 2) × 1000` per axis with a step; omitted
  without one and when the corner is negative (the terms are `xsd:nonNegativeFloat`), which
  `waters_imaging` records. Bruker writes none (stage offset unknown).
- **`--keep-contact`** (config `keep_contact`, owner decision D11): the mzML/imzML header's
  `<contact>` — name `MS:1000586`, affiliation `MS:1000590`, address, URL, e-mail — is carried into
  the archive's `file_description.contacts` (the spec's slot) and as `<contact>` after
  `</sourceFileList>` in both mzML exports. The default still drops it, now with one info line
  naming the contact (Example_Continuous: Thorsten Schramm; bladder: Andreas Roempp).
- **The FlexImaging sequence's image, registered by its teach points (D8).** A Bruker MALDI run
  converted beside its `<stem>.mis` lost the photo its regions were drawn on, and an `--image` on
  such an archive got no placement at all (0.16.x): the pixel grid is the bounding box of the
  acquired regions, not the photo's extent, so the full-extent assumption would misplace it by up
  to 11.5 MS pixels. Every timsTOF lane (TSF, TDF native, `--bruker-sdk`, `--no-ims-compact`) now
  embeds the `<ImageFile>` found beside the `.mis` verbatim as `images/image_0000.<ext>` with an
  affine `image_px -> ms_px` computed from the `<TeachPoint>`s (image px → stage µm), the frames'
  raster indices and `MotorPositionX/Y` (least-squares lattice, rotated or mirrored stages
  included) and the `<ReferencePoint>` laid on the one raster node that keeps every acquired spot
  inside its `<Area>`: `registration_quality: teach_points`, with the teach points, the reference
  point, both affines, the stage − motor translation, the fitted step and the residuals recorded
  under `registration` so a reader can redo it. Both MSV000088438 runs land within 0.001 MS px of
  flexImaging's own spot lists (276 and 240 spots). A missing image, an `<ImageFile>` with a path,
  fewer than three or collinear teach points, frames without motor positions or an ambiguous
  placement warn once and are recorded in `bruker_maldi` (`sequence_image`, `registration`,
  `not_registered`); nothing is embedded then. The photo is large next to the signal: 8.9 MB, 91 %
  of MSV000088438's TSF archive (9.8 MB, now that the lane drops `analysis.tsf_bin`) and 62 % of
  the native TDF one (14.2 MB; 5.4 MB without it); `--drop-aux 'images/*'` removes it. Exactly one
  image carries the registration: a later `--image` gets it only as the sequence's own image,
  supplied by its `<ImageFile>` name on the `.mzpeak` → `.mzpeak` lane when it was not beside the
  `.mis`; every other image, a same-sized one included, is embedded without an affine and a warning
  says why (a photo of another target proves nothing by its size: both MSV000088438 photos are
  8064 × 6048 `IMG_0000.jpg`). An image the archive already holds (same SHA-256) is not embedded
  twice. Manual §4.3, §8.

### Changed

- **The transformations a conversion applied are mirrored into its processing method.** The index
  `transformations` list (D15) had no counterpart in `data_processing_method_list`.
  - Each entry is now a `transformation` userParam of `mzpeak_convert_conversion`'s method, in the
    index and in every metadata footer.
  - MS:1003901 `zero intensity point trimming` is added first when a zero-trimming entry is present
    (`zero-run-mask`, `shimadzu:span-trim`, `agilent:drop-zero-samples`).
  - The validator's processing-method cv_mapping rule still passes: 6/6 PASS on the real-data and
    fixture archives.
- **The box harness checks the box converter's version before dispatching any job, with
  `BOX_AUTOUPDATE=0` too.**
  - What was wrong: with the updater off, which is the documented workaround when it fails,
    box_convert.sh did not check the version at all. A stale exe converted the whole manifest, and
    only corpus_reconvert's stamp check noticed afterwards (`built by mzpeak-convert X, not Y`).
  - What happens now: it asks the exe the jobs will run for `--version` (one ssh command, no
    update). If the box answers another version or none, it exits 3 with "no job dispatched" under
    `BOX_REQUIRE_VERSION=1` (corpus runs set this), and only warns otherwise.
  - Measured: the live box's exe reports 0.15.0, so a run that requires v0.16.0 gets no job.
- **The box tools work from a git worktree.** `tools/box.env` is gitignored, so `--box`
  (box_convert.sh) and box_convert_scp.sh died in a worktree on `BOX_SSH: parameter null or not set`
  until someone copied the file across. Both now use the main checkout's `tools/box.env`, found with
  `git rev-parse --git-common-dir`, and say which file they used. A worktree's own file still wins.
- **Signal row groups are bounded by bytes as well as rows.** In the chunked layout a row is a whole
  chunk, so a row cap alone did not bound a group: 8192 timsTOF grid chunks came to 270–460 MiB of
  uncompressed pages per group (PXD076703), a Shimadzu profile facet sat in one 85 MiB group (the
  validator's `data_row_group_not_monolithic`), and the peak facet had no byte bound at all.
  - A group now ends at its row cap or at 48 MiB of Arrow buffers, whichever comes first, decided
    from the input batches alone. A conversion writes a spectrum as one batch and starts a new group
    rather than split a spectrum that fits one; only a batch larger than a group is split.
  - Every signal facet follows it: `spectra_data` (beside its 16 MB compressed flush),
    `spectra_peaks` (the serial and parallel encoders share one cutter and stay byte-identical; the
    serial path's 64 MB flush is gone), `chromatograms_data`, wavelength data, the point-column prune
    rewrite, and the filter lane. The filter lane and the prune rewrite cut 1024-row reader batches,
    so their cuts can fall inside a spectrum, as the row cap's always could.
- **A chunk's m/z bounds are byte-stream-split with the dictionary off.** Nearly every bound of an
  LC-MS run is distinct, so the dictionary held the values again, once per row group: at 1 → 4
  groups the Lumos peak facet's two bound columns grew 21 % each. Without the dictionary the bounds
  are 23–38 % smaller and the facets above shrink. A centroid facet with few distinct bounds grows
  slightly (QC01 +0.05 %, the ltpmsi-chilli imaging run +0.10 %). The reference implementation leaves
  the bounds to the dictionary; this is a deliberate deviation.
- **A filtered archive numbers what it keeps 0..n-1.** A rewrite with `--rt` / `--ms-level` kept each
  survivor's original, sparse index, but the spec numbers spectra 0..n-1, and the HUPO reference
  reader (row count, lookup by index) raised `KeyError` on such an archive. This reverses the promise
  of 0.5.0, "index-stable — spectra are never renumbered".
  - The kept spectra are renumbered in index order in every facet that holds a spectrum index:
    `spectra_metadata.index`, the secondaries' `source_index`, `precursor_index` (the parent's new
    index, null when the parent was filtered out), the data facets' `spectrum_index` (point and chunk
    layout, the timsTOF grid facet included) and the Thermo trailer facets' `ordinal`. A scans
    facet's `scan_index` and `product_index` restart at 0; wavelength spectra are renumbered the
    same way. Ids stay the source's.
  - A `precursor_id` or scan `spectrum_reference` naming a filtered-out spectrum is nulled, in the
    chromatograms' precursor facets too, with one warning per facet giving the count; one the archive
    cannot resolve is kept. `encoding_prescan`'s `int32_fallback.spectrum_index` takes the new index,
    null when its spectrum was filtered out.
  - The index's `filter` block lists the renumbered entities under `renumbered`. Footer counts keep
    their definitions.
- **A filtered facet keeps its source's encodings and Parquet layout.** Through 0.16.0 the rewrite
  took Parquet's defaults beside fixed rules that the default dictionary overrode: every column came
  out dictionary-encoded, in format 1.0, in pages of at most 20,000 rows, with no sort order. Each
  column now takes its source column's dictionary setting and value encoding, and each facet its
  source's format version, sorting columns and bloom filters and the page limits a conversion gives
  it. Keeping every spectrum (`--rt 0-100000`), content identical, against the source:
  - QC01 point peak facet: +26.9 % with 0.16.0, −1.9 % now; a Thermo point profile facet +44.5 % →
    −1.9 %; PXD059079 2485's grid facet +16.8 % → +4.2 %; the MFA381 archive +10.2 % → +1.2 %; a
    chunked Thermo archive +2.2 % → −1.1 %.
  - The lane writes at zstd level 5, the converter at 3 (22 on the chunked timsTOF facet). On an
    archive this version wrote, a rewritten spectrum signal facet is 1.9 % smaller to 0.3 % larger
    than its source, and a timsTOF grid facet 4.2 % larger; at the source's own level the chunked
    facets match their source to 0.08 %.
  - The one column group not followed: a chunked archive written by 0.16.0 or earlier holds its
    chunk bounds (`*_chunk_start`/`_end`) dictionary-encoded, and followed, every row group the
    byte cap makes paid for that dictionary again (the corpus Lumos peak facet +1.19 %, MFA381's
    +2.3 %). Those two columns are re-encoded the converter's way — byte-stream split, dictionary
    off (owner decision D16; the Lumos facet −0.98 % against its source; not on every archive the
    smaller choice: a 0.16.0 QC01 archive comes out +0.07 % against followed, both below the
    source) — while every other column still follows the source and the values are unchanged.
- **imzML: a single pixel size the rule keeps is written on both axes.** The IMS vocabulary
  defines `IMS:1000046` as the y size too when no `IMS:1000047` is stated, but a reader that
  does not know that default saw no pixel size at all, and `metadata.imaging.pixel_size_um` was
  absent. An area root or a single length is now written as `IMS:1000046` ("pixel size (x)") and
  `IMS:1000047` ("pixel size y"), same value and unit, and `pixel_size_um` is `{x, x}`. A single
  `IMS:1000047` stays alone. A Waters single-row run keeps its lone `IMS:1000046` and no
  `pixel_size_um`. An mzML with positions is not run through the rule: its scan settings stay as
  stated and a lone `IMS:1000046` there gives no `pixel_size_um`.
- **imzML: x and y pixel sizes are compared with the stated extent.** Where an axis states its
  pixel count and max dimension and `value × count` is not that dimension, the conversion warns
  and lists it in the `imaging_pixel_size` row's `extent_mismatches`. The values are written as
  stated.
- **`--no-numpress` is no longer described as lossless.**
  - What was wrong: the help, manual and README called delta chunks lossless. Delta stores
    `fl(a − b)`, and `b + fl(a − b) == a` is guaranteed only for `a ≤ 2b`. A sparse list is cut
    into chunks far wider than `--chunk-size`, so a 64-bit m/z more than twice its predecessor
    comes back one unit in the last place off at any mass, and the error carries into the values
    after it in the chunk.
  - Measured: 6 of 360 points of a ToF-SIMS-like file (1.8e-15 Da); 7 of 6,281 in 200 generated
    centroid spectra over m/z 50–5000, 3 of them above m/z 1000 (2.3e-13 Da).
  - Now: the wording says so, the `fidelity` block counts the chunks and bounds the error, and
    `--lossless` is the flag for a bit-exact archive. 32-bit m/z values stay exact under delta.
- **The summed TIC and base-peak chromatograms are the same on both export routes.** The direct
  export summed every spectrum, from its stated total ion current where it had one, and named the
  base-peak trace `BIC`; an archive holds `BPC` over the MS1 spectra (201 points against 15 for
  `swath.api-sample-centroid`). Every route now writes `TIC` and `BPC` with a point per MS1
  spectrum, summed from the signal written, and only for a kind the source or archive lacks.
  Nothing is summed over a run without an `ms level` 1 spectrum: an MS2-only file, or an imaging
  run whose pixels state `ms level` 0, is exported without a summed pair, where it used to get one
  over whatever spectra it held (2,826 points at time 0 for `Test_P15_r2`).
- **Off-grid m/z of a grid facet are byte-stream-split, without the dictionary.** In a facet with
  an `mz_grid` column the values column holds only the spectra that are on no grid: whole spectra
  of 64-bit m/z, nearly all distinct, which the dictionary held over again in every byte-capped
  row group (the native SCIEX facet of PXD011326 grew 0.8 %, +9.3 MB, in 0.17.0-rc.1). Measured
  through `--tof-grid` on an mzML slice of a SCIEX run with 160 of 1,079 spectra off the grid:
  the column 18,151,745 → 12,870,470 bytes (−29.1 %), the facet 34,539,254 → 29,258,089
  (−15.3 %), every value identical. The native SCIEX lane itself is not measured yet. A chunk
  facet without a grid column (delta, numpress) is untouched.
- **ims-compact window limits are values of the mobility grid.** A diaPASEF or ddaPASEF window's
  1/K0 band and its selected ion's 1/K0 were evaluated in the vendor library's order of
  operations, 1 to 4 units in the last place off the values the archive's own mobility grid
  decodes to, so a frame cut by its stated bands put boundary points outside their window
  (2485.d: 5,327 points in 2,945 of 15,977 windows; on its first 40 frames 86 limits off and 72
  boundary points outside, now 0 and 0). They are evaluated as the grid is, as the
  `--no-ims-compact` lane's already are. Measured on the native reader; the `--bruker-sdk`
  reader carries the same change. ims-compact archives need a rebuild to carry it.
- **A continuous-mode imzML keeps its zero runs and its one m/z axis** (owner decision D2). When
  the header states `IMS:1000030` (continuous: every pixel the same m/z array), the zero-run mask
  that is right for processed data cut each pixel to a different subset of that array, under its
  own numpress fixed points, so one source m/z decoded to several values (171.33333 → 8 values on
  Example_Continuous). The mask is now off for continuous input (no `zero-run-mask` is declared
  because none is applied; `--keep-zero-runs` stays the manual override for processed input), and
  the marker gains `metadata.imaging.storage_mode` (`continuous` | `processed`, from the header)
  and, for continuous input, `shared_mz_axis` — true when every spectrum's m/z array is
  bit-identical, false with a warning counting the spectra that differ. Example_Continuous:
  262,812 → 238,454 B (−9.3 %), all 9 pixels decode to the one 8,399-point axis, intensities and
  m/z equal to the source (its axis is 32-bit values, so the m/z default above chooses exact
  delta; `--no-numpress` 238,133 B, `--lossless` 232,518 B). Processed inputs (bladder, chilli,
  GBM, DESI, Example_Processed) change by the index alone under the mask (bladder +111 B on the
  unit's branch; the m/z default applies to them as to any input).
- **`ms level` 0 on an MS1-typed spectrum is written as level 1** (owner decision D6). The 2012
  ms-imaging.org example files, the DESI set and GBM Test_P15_r2 type their spectra `MS:1000579`
  and state `ms level` 0, which readers' MS1 filters and the summed TIC/BPC pair (MS1 spectra that
  state a time) skipped. Such a spectrum is now stored (and exported) at level 1, declared
  `imzml:ms-level-0-as-1` and warned about once with the count (Example files 9, GBM 2,826, DESI
  17,952).
- **An `.ibd` that does not begin with the stated UUID is refused** (owner decision D7). The two
  files are not the pair the imzML describes and the signal could be another run's; 0.17.0-rc.2
  warned and converted. Nothing is written now, on the archive lane and the direct mzML export
  alike, with a message naming both UUIDs (an empty or truncated `.ibd` is named by its length:
  "no UUID (the .ibd is 0 bytes long)"); `--force` converts anyway — the option's help and §4 row
  now say so — warned, declared `imzml:ibd-uuid-mismatch`, `provenance.ibd_uuid_found` recorded.
  A checksum mismatch alone (chilli) keeps warning, recording and converting.
- **`metadata.imaging.mz_range`** is `[min, max]` of the **stored** m/z arrays over the run (the
  mask's own rule, per spectrum) on the imzML and mzML-with-positions lanes (owner decision D10);
  bladder `[400.00003, 999.99868]` (on 34,839 of its 34,840 spectra the mask moves the first or
  last stored point inward). The manual explains that a TIC image is a join of
  `spectra_metadata.total_ion_current` with the scan positions (bladder: 0.16 s, 0.9 % of the
  bytes).
- **imzML pixel-size rule: a contradicted unit is read both ways (owner decision D4).** 31 of 479
  public files state `UO:0000015` (centimetre) named "micrometer"; only the name's reading was
  tested, so 0.005 cm × 3 px = 150 µm was dropped. Both readings are tested against pixel count ×
  max dimension; the one that passes is written (the accession's in µm, declared
  `imzml:pixel-size-unit-from-accession`); neither passing, or nothing to test, drops the size
  (`imzml:pixel-size-dropped`, naming both readings) — through rc.2 a two-value pair in that state
  was written in the name's unit. Theodoros's unit_contradiction fixture stays dropped.
- **Waters single row (owner decision D5):** the lone `IMS:1000046` stays and the marker still
  writes no `pixel_size_um`; `waters_imaging.y.step_source` and `provenance.pixel_size.y` now
  record that the y size is the vocabulary's default of x, not measured.
- **The direct mzML/imzML → mzML lane reads the source's text once** (stated zeros, each
  spectrum's `sourceFileRef`, the imaging term) and skips each spectrum's arrays; through rc.2
  these were three passes. Fixed cost per run −18…−24 % vs rc.2; the lane still takes 35–50 %
  longer than 0.16.0 on the same file, per spectrum (the source's arrays written as held, the
  byte sinks, `<fileChecksum>`), stated in the manual's §4.1.
- **The chromatogram placeholder row is marked.** The one row a time-less run gets (it holds
  `chromatograms_data` open) carries the user param `placeholder chromatogram`;
  `mzpeak-convert <archive>` says `chromatograms: 0 (one placeholder row: the run has no
  chromatogram)`; the export skips it by the marker (by its empty id for older archives). The
  footers stay as they were — `chromatograms_metadata` 1 (the validator's
  `chromatogram_count_agreement` requires footer = rows), `chromatograms_data` 0 (D1: max index
  + 1, 0 when empty) — the same pair a centroid-only run has on `spectra_metadata`/`spectra_data`.
- **Corpus harness: the box's `--no-vendor` default reaches only units no descriptor governs; an
  archive stamped on another lane than its descriptor pins is stale; `--restamp`.** The default
  used to apply to every recipe without flags, so ten corpus archives carry a flag their
  descriptors never asked for and a unit the box built bare (the BAF unit, D17) could not be pinned
  to what built it. A described dataset without flags now converts with the converter's defaults
  on the box as it always did on the host. `is_current` trusted an existing stamp on version and
  recipe alone, so three SciEX archives stamped with the box's msconvert fallback
  (`--via-msconvert --tof-grid auto`) under descriptors pinning no lane counted as current
  (PXD065872 241213_Ozaki_Brain_1_SWATH, MSV000095995 20240826_RNAseB_Reduced_50ngul_1ul_MRM_03,
  PXD071869 08_SWATH_1E_1H): the stamp's `options` line is now compared with the descriptor's
  flags through the same check as the stamp step (`LANE_FLAGS`), a mismatch is printed once per
  run and the archive rebuilt or reported, and the recorded argv is split on whitespace where the
  shell splitter rejects it (an apostrophe in a vendor folder's name raised ValueError out of the
  stamp step); the stamp reads the archive's LAST conversion, so an export of an older archive
  converted again is stamped with the version that ran. `tools/corpus_reconvert.py --restamp`
  re-stamps an archive whose recorded `conversion options` already equal its edited recipe (lane
  check included), so a descriptor re-pinned to what the box built does not force a no-op
  rebuild. Dry run over the 200 corpus stamps: exactly those three lane mismatches.

### Fixed

- **Imaging input keeps its imaging on every lane** (review B9–B13).
  - `--tof-grid auto|on` no longer sends an imaging run (imzML, an mzML with positions, a MALDI `.d`
    under `--no-ims-compact`) down the TOF-grid lane, which wrote no position columns, no `IMS`
    vocabulary and no marker. Such a run is converted on the standard lane with f64 m/z, with a
    warning.
  - An optical image never marks a run imaging. `--image` on a run with no pixel positions is an
    error, and an auto-discovered `<stem>-opticalimage.*` beside such a run is skipped with a
    warning.
    Before, both invented `is_imaging: true` from an imzML header's counts, or from nothing.
  - Positions the six probe spectra miss are no longer lost. An mzML whose probes state no position
    is searched in full for `IMS:1000050/51` (a byte search, 2.5 s on a 6.4 GB mzML); a
    `position_z` stated only on spectra the probes skip gets its column. The marker is written only
    once a position was; the `IMS` vocabulary whenever the position columns are.
- **Pixel positions are checked before they are written.**
  - A scan's x and y must both be pixel indices, integers from 1 to 2³² − 1; otherwise the position
    is removed from its scan, z included, and declared `imaging:invalid-position-dropped`. Before,
    an out-of-range or negative value became null on one axis only, and a 0 was written as 0.
  - A stated z that is not a pixel index is removed alone, declared
    `imaging:invalid-position-z-dropped`.
  - Pixel counts derived from the positions go into the scan-settings entry that states the pixel
    size, or into a new entry under an unused id (before, `scansettings1` was reused), and take
    every
    positioned scan into account. An entry stating one axis's count is the grid entry.
  - A stated count that does not bound the written positions is set to the largest position and
    declared `imaging:pixel-count-raised-to-positions`.
- **`--image` on an existing imaging archive** (`mzpeak-convert run.mzpeak -o with.mzpeak --image
  slide.png`) places the image on the grid of the archive's `metadata.imaging` marker and adds it to
  `images[]`; it was refused on every archive. An archive with no marker still refuses `--image`; an
  image removed with `--drop-aux` leaves `images[]` too.
- **An SDRF replaced on an existing archive** (`--drop-aux 'sample_metadata/*' --sdrf new.tsv`) is
  described by its own `sample_metadata` / `study` blocks; the new member used to carry the old
  file's SHA-256 and accession.
- **The Waters imaging grid fit is fail-safe** (review B14/B15): the step the method declares, or an
  exact lattice, or no grid at all.
  - **Declared step:** `methodfile.xml` `DesiXStep` / `DesiYStep`, or any setting ending in `XStep`
    /
    `YStep` (case-sensitive, in mm), when the laser positions lie within a quarter step of it.
  - **Otherwise an exact lattice,** as the stage's float32 set points are: positions within 1 µm are
    one; the step is the largest gap of 3 µm or more between neighbouring distinct positions whose
    lattice, laid at that gap, holds all but 1 % of the scans in one 1 µm window; a position within
    half a µm of its grid point is on it; the pitch is refined within float noise only.
  - **Fixed by it:** exact sparse rasters no longer lose every position; spot arrays,
    tissue-microarray
    cores and regions one or two columns wide keep their step; a stray a fraction of a step off no
    longer seats that fraction; float32 noise is snapped off (3 µm steps included); a 33.33 µm step
    is not rounded to 33.3 µm where the positions tell them apart.
  - **Refused rather than guessed** without a declared step: jittered positions, a serpentine lag,
    regions on lattices offset from one another, rotated rasters, a continuum of positions, and a
    lattice that is a fraction of a coarser one needed only by stray scans. Such a run gets no
    positions and no marker; `waters_imaging.no_grid` states why. `waters_imaging` records each
    axis's `step_source` and the `declared_steps_mm`.
- **Waters laser positions come from every written function**, not function 1 only; the lock-mass
  function's scans get no position and stay out of the fit (`lockmass_scans_excluded`).
- **A Waters single row or column keeps the other axis's pixel size**: pixel size and max dimension
  are written per axis whose step is known; `metadata.imaging.pixel_size_um` still only when both
  axes have one.
- **Stray Waters scans no longer take imaging away from the run.** Up to 1 % of the positioned scans
  may lie off the grid, or far outside the raster at one position (the stage parked at home): they
  are written without a position, counted (`off_grid_scans_dropped`) and declared
  `waters:off-grid-position-dropped`. A region far off the raster that spans columns (a QC spot)
  keeps its pixels.
- **Bruker MALDI, beam-size fallback** (B16): `BeamScanSizeX/Y` becomes the pixel size only when
  every
  positioned frame states the same finite, positive size (before, a NULL on some frames was skipped
  and +inf passed). A beam size that is not a number counts as unstated instead of dropping the
  frame's position; `bruker_maldi.frames_without_beam_scan_size` counts them.
- **Bruker MALDI, FlexImaging `.mis` plausibility** (B16): a `.mis` the regions do not map onto is
  not
  used — neither its region names nor its raster step — with a warning and
  `bruker_maldi.mis_rejected` (file, reason). It is rejected when a `RegionNumber` has no `<Area>`,
  or
  when no single offset puts every region's `MotorPositionX/Y` inside its area's stage bounding box
  (a rectangle's four corners or a polygon's vertices, placed by the teach points) within half a
  raster step. Both MassIVE MSV000088438 runs pass; every other order of their four areas is
  rejected.
- **timsTOF native lane, empty frames** (B16): an empty frame (`NumPeaks = 0`) takes its `Frames.Id`
  as
  its spectrum id, not its position + 1, so gapped ids no longer collide and a MALDI frame's
  position
  attaches.
- **imzML pixel size** (B17): a single value is tested against its own axis's count and max
  dimension
  (the other axis only when its own states none), both in one length unit, each in the unit it is
  written in (the unit name's when mzdata knows it, else the accession's); a value without a length
  unit is tested as micrometre; the square root of an area keeps the area's length unit (mm² → mm).
  A stated unit is kept in the single- and two-value case alike. Each `imaging_pixel_size` row's
  `written_um` gives the `unit` its value is written in.
- **A hot rollback journal is rolled back, in a copy.** Vendor SQLite databases are opened
  `immutable=1`, which skips SQLite's hot-journal check, so the `-journal` of a crashed or
  still-writing acquisition was ignored. A `-journal` starting with the journal magic is now handled
  like a non-empty `-wal`: database and journal are copied into a private scratch directory, rolled
  back there, read into memory, and the scratch directory removed — also when the raw files are
  read-only. A zero-byte or zeroed-header journal (the 32 HyStar journals in the corpus) is not hot.
- **Unix file names holding a `\` or not in UTF-8 open the right file**: the SQLite URI is built
  from
  the path's bytes, percent-encoded. Only Windows paths turn `\` into `/`; drive letters and UNC
  paths are unchanged.
- **WAL-mode HyStar databases** (`chromatography-data.sqlite`) are read for their device traces,
  which
  were skipped with a warning.
- **No spurious "removed incomplete …mzpeak.prescan{k}.tmp" warnings**: every Waters conversion
  logged
  four for the encoding pre-scan's trial archives; they are now removed quietly.
- **An empty chunked spectrum facet is a chunked facet.** A spectrum facet with nothing written to
  it
  got point columns (`mz`, `intensity`) and `point` array-index entries under the `chunk` prefix —
  every spectrum facet of an SRM/MRM run with empty spectra, and the profile facet of a
  centroid-only Thermo run (66 facets in 35 corpus archives, all with zero rows). They now carry the
  chunk columns a default-typed spectrum would have. Archives from earlier releases still read.
- **`--layout point` stays point on lattice data**: a centroid list on a fixed-point lattice no
  longer
  gets the fitted linear grid (a chunked peaks facet beside the point data facet); the native
  Shimadzu lane applies neither of its grids under `--layout point`.
- **`shimadzu:coarse-mz` is declared whenever the glue read the coarse field**
  (`MZPC_SHIMADZU_COARSE_MZ=1`), also under `--no-mz-lattice` and on a profile-only run.
- **Scan settings use the schema's key**: `scan_settings_list[].source_file_references` replaces
  `source_file_refs`. Both spellings read, and so does an entry that states neither key or omits
  `targets`.
- **The native Shimadzu lane states the instrument's own model term**, resolved against the PSI-MS
  vocabulary mzdata embeds (`LCMS-9030 wo PDA` → MS:1002998, `LCMS-9050` → MS:1003568); a model the
  vocabulary lacks gets MS:1000124 with the stated name as its value. Every `.lcd` used to be
  MS:1002998.
- **Box harness** (`tools/box_convert.sh`): a job goes to the Windows box as a file (`-JobFile`),
  not
  over ssh stdin, which stalled on slow links; every job is capped by a watchdog
  (`BOX_JOB_TIMEOUT`, default 6 h) and every upload by `BOX_SCP_TIMEOUT` (default 300 s); a pool
  slot frees when any job ends, not only the oldest.
- **Every mzML export records its conversion as the default processing.** mzML 1.1 requires at
  least one `dataProcessing` and a `defaultDataProcessingRef` on `spectrumList` and
  `chromatogramList`; mzdata's writer names the list's first entry there and writes the attribute
  only when the list is not empty, and only an mzML source brings entries (the archive reader
  restores none of the archive's lists). So every export of a Bruker TDF/TSF/BAF, Thermo `.raw`,
  Agilent profile `.d`, Windows vendor file or `.mzpeak` came out with `<dataProcessingList
  count="0">` and no default — an archive's export with `<softwareList count="0">` as well — and
  OpenMS 3.5.0 `FileInfo` / `SwathFile::loadMzML` stop at "Required attribute
  'defaultDataProcessingRef' not present!" (found by DIALibGen's identification on timsTOF diaPASEF
  runs). The prologue all four mzML lanes share (`fixup_mzml_run_metadata`) now puts
  `mzpeak_convert_to_mzml` first: software `mzpeak-convert` (this version) doing MS:1000544
  `Conversion to mzML`, with the path-free `conversion options` the archive lanes record, after the
  methods of the processing a source's spectra point at by default, as msconvert extends a
  re-written
  mzML's history. That also ends a drift older than this fix: the writer ignores the default an mzML
  source declares, so its spectra moved to whatever processing came first (`tiny.pwiz.1.1.mzML`:
  from `pwiz_processing` to `CompassXtract_x0020_processing`). The source's entries stay listed
  after
  the step; an array's redundant reference to the source's default is left out, so it inherits the
  step that extends it. A re-export of this tool's own mzML reuses its software entry and gives the
  step a fresh id (`mzpeak_convert_to_mzml_2`). OpenMS 3.5 `FileInfo` refuses the 0.16.0 exports of
  PXD059079 2485.d, of both its archive kinds and of a Thermo `.raw`, and reads all of this
  version's (the `.d`: 16,377 spectra); on a timsTOF diaPASEF run capped at 20,000 spectra,
  OpenSWATH assigns the precursors of the export. The run's id, the empty `softwareRef` and the
  empty `precursorList` of 0.16.0's exports are fixed too (below).
- **A timsTOF `.d` → mzML writes each diaPASEF window's 1/K0 limits in order, on the vendor
  model, bracketing the window's own peaks.** `--to mzml` wrote mzdata's TDF params as they come:
  the spectrum-level `ion mobility lower limit` from the window's first scan, the larger 1/K0
  (1.3437 over an upper limit of 1.2910 for the first window of PXD059079 2485.d), on every MS2
  spectrum — OpenSWATH assigns precursors with a strict `lower < IM < upper` and matched none; on
  2485.d all 15,977 windows were inverted and all 6,752,874 MS2 peaks outside — and on timsrust's
  linear map, while the spectrum's mobility array is on mzdata's ModelType-2 calibration. The lane
  now applies `bruker_native::TdfMobilityRemap`, as the `--no-ims-compact` archive lane has since
  0.9.6: the pair ordered, it and the scan and selected-ion 1/K0 on the ModelType-2 model
  (1.305615 < 1.332387 < 1.359142 for the first window of PXD059079 2485.d, the ims-compact lane's
  values), and the window band on the selected ion as `userParam`s. Ordering alone would not have
  done: 8.9 % of the MS2 peaks of a real run's first 2,000 window spectra lie outside their
  window's ordered linear limits. The remap now also evaluates the model in mzdata's own
  arithmetic, at the scan snapped back onto the half-scan grid the linear round trip leaves by
  ~1e-13: a window's upper limit is bit for bit the array value of its first scan. Evaluated in
  the SDK's order, as the remap did, the limit fell 1 to 4 ulp short at half to two thirds of all
  scans, and 1.5 million of the 2.2 billion MS2 peaks of a full diaPASEF run lay above their window
  by up to 2.2e-16 (a 0.16.0 `--no-ims-compact` archive of 2485.d: 8,624 peaks in 4,885 windows);
  now none lies outside, with no tolerance, and 11,011 of 2485.d's 15,977 windows have a peak on
  the upper limit. `--no-tims-recalibration` stays inert on this lane (and says so; the export is
  identical): the arrays cannot leave the model, and limits on the linear map would miss 9 % of
  the peaks.
- **The mzML `<scan>` of a diaPASEF spectrum lists its cvParams first.** mzdata's TDF reader puts
  the
  `window group` userParam before the MS:1002815 cvParam, which the mzML schema forbids (one XSD
  error per MS2 scan). Every mzML lane that demotes MZP params now also puts each param list's
  cvParams first, keeping each kind's order.
- **An archive → mzML export carries each peak's ion mobility.** The archive reader collapses the
  peak facet into a peak list with no room for it, so the export of a timsTOF archive — and of any
  archive holding a mobility array per peak — wrote m/z and intensity only. Such a spectrum is now
  exported from the facet's arrays (MS:1003006 `mean inverse reduced ion mobility array`, m/z
  ordered, 32-bit float intensities as before). A `--no-ims-compact` archive holds one spectrum per
  diaPASEF window and now exports like the `.d` (2485.d: the same 15,977 windows and limits, every
  peak inside). An ims-compact archive holds whole frames, on the chunk grid since 0.14.0: each is
  exported as one spectrum, with every window's precursor and no mobility limits of its own
  (2485.d: 3,594 MS2 frames, 9,226,605 peaks, each with its 1/K0; the corpus's 0.15.0 archive
  exports the same), and the export warns that a reader assigning precursors by mobility window
  (OpenSWATH's diaPASEF mode) needs the `.d` exported with `--to mzml`, or a `--no-ims-compact`
  archive. The warning is for an ims-compact archive alone (the one kind with an `ims_calibration`
  block): an MS2 spectrum of any other source with a mobility array but no window limits lacked
  them in its source too. Through 0.16.0 the export wrote the same frames without mobility, and
  OpenMS refused them for want of a default processing. Such a spectrum's peaks are read twice, as
  a peak list and as arrays: the `--no-ims-compact` archive of 2485.d exports in 211 s instead of
  139 s, the ims-compact one in 37 s instead of 29 s.
- **A timsTOF `.d` with a ModelType-2 m/z calibration exports its m/z to mzML at the right
  magnitude.** 0.14.0 put the mzdata archive lanes (`--no-ims-compact`, the fallback) on
  timsrust's two-point chord for such a file, because mzdata 0.67.1 reads every `MzCalibration`
  row as ModelType 1; `--to mzml` kept mzdata's reading and wrote the first frame of the corpus's
  SBA415 run as m/z 21.03 … 35.95 instead of 270.18 … 1055.84 — and the ims-compact archive
  export's own warning sends diaPASEF users to that lane. It now switches to the chord too, and
  says so (mzML has no `transformations` list for `bruker:mz-calibration-chord`): over SBA415's
  first 200 spectra (1.69 M peaks) the export agrees with the `--no-ims-compact` archive's to
  2.6e-4 ppm. The chord is −5 … −11 ppm off the vendor model; the default ims-compact archive keeps
  the model up to its declared calibrant correction. `tests/tdf_mzml_modeltype2_mz.rs`
  (corpus-gated) checks the first frames' m/z against the run's acquisition range.
- **A file name that is not Unicode no longer aborts a conversion.** The recorded `conversion
  options` came from `std::env::args`, which panics on such an argument (a Latin-1 name on Linux):
  every archive conversion of the file aborted, and recording the mzML step would have aborted every
  mzML export too. It is now read through `args_os` and recorded lossily. A path is reduced to its
  last component wherever it contains `/` (Windows takes `C:/Users/…` as readily as `C:\Users\…`,
  and such a path used to be recorded whole), `--flag=path` keeps its flag, and a path ending in
  `..` no longer comes back in full.
- **A timsTOF run whose frames reference several `TimsCalibration` rows is named.** Every 1/K0 the
  converter computes uses the first ModelType-2 row, where the SDK and mzdata use each frame's own;
  every run seen references one row, and one referencing more now draws a warning.
- `tests/mzml_data_processing.rs`: the processing contract (non-empty list, every `softwareRef` and
  element-level `dataProcessingRef` resolving, both lists' default ending in this version's
  `Conversion to mzML`, unique ids) on the `--to mzml` export of an mzML (the chain extends the
  source's default), of that export again, of a Thermo `.raw`, of a file with a Latin-1 name, and on
  an archive's export; an archive holding a mobility array per peak exports it value for value, and
  one whose MS2 spectrum has a precursor and a mobility array but no window limits exports it
  without the whole-frame warning. Corpus-gated, a 2485.d export with and without
  `--no-tims-recalibration` and both of its archive kinds: every MS2 window ordered, equal to its
  band, around its 1/K0, and bracketing its own mobility array exactly, with peaks on the upper
  limit; the whole-frame warning on the ims-compact archive's export and not on the
  `--no-ims-compact` one's. Unit tests: the prologue on a source with no processing, with its own
  (default not first), and with this tool's step already in it; the lane's per-spectrum step
  through the mzML writer; the remap bit for bit against mzdata's model at every scan of two runs,
  and within 4 ulp of the SDK order; the recorded command line. The mzML reader they share is
  `tests/common/mzml_meta.rs`.
- **Two conversions of same-named inputs in one process no longer share a temp copy.** The UTF-8
  transcode, gunzip and sanitized copies were named `<prefix>-<pid>-<stem>`, so a second conversion
  of a file with the same stem in the same process wrote into the first one's copy ("writing
  transcoded …: Invalid argument"; an in-process test flaked once). Each copy is now
  `<prefix>-<pid>-<n>-<name>`, where n is a process-wide counter, and it is created exclusively.
  Cleanup is unchanged.
- **Archives declare the PSI-MS version they actually resolve terms against.** `cv_list` stated MS
  4.1.249, a string hard-coded in the vendored writer since 0.7.3, while mzdata 0.67.1 embeds
  4.1.258. The validator reported "the archive declares MS 4.1.249". The version and the tag-pinned
  URI (`…/psi-ms-CV/v4.1.258/psi-ms.obo`) are now read from mzdata's embedded vocabulary, so
  archives and mzML exports agree on 4.1.258. UO and IMS have no copy inside mzdata and stay pinned;
  a test checks that each declared version names the release its URI pins.
- **mzML/imzML cross-references that name nothing are dropped and declared.** A scan's
  `instrumentConfigurationRef`, a processing method's or instrument configuration's `softwareRef`,
  and the run's default configuration, processing and source file used to pass into the archive
  whether or not the source's lists held the id. GBM `Test_P15_r2` stored all 2826 scans as
  configuration 1 of a list holding only 0, and the synthetic imzML named processing `dp1`, which it
  does not have.
  - Each such reference is now dropped: a scan's configuration becomes null, a softwareRef becomes
    empty, and a run default names the first entry of its list.
  - The archive declares `mzml:dangling-reference-dropped`, and the run warns once, counting each
    kind and naming the ids as the source states them.
  - Entries mzdata skips for being self-closing (`<software/>`, `<sourceFile/>`,
    `<instrumentConfiguration/>`) are read back from the header first, so a reference to one is
    kept. LA-ESI `Thaliana`'s MALDIquantForeign 0.12 is back in the software list.
  - The 146 corpus mzML/imzML inputs under 40 MB convert unchanged; Test_P15_r2 is the only corpus
    source with a real dangling reference.
- **An archive's mzML export keeps every precursor's activation.** The vendored reader read only an
  activation's `parameters`, but the writer keeps the dissociation method and the collision energy
  in columns of their own. So every precursor of every archive came back with no method and an
  energy of 0. The exports of PXD059079 2485's archives (ims-compact and `--no-ims-compact`) wrote
  `collision energy 0` and no CID on all 15,977 precursors, where the `.d`'s export states CID at
  25.0–49.3 eV. Both columns are now read (a deliberate deviation from the reference reader). The
  15,977 precursors match the `.d`'s export field for field, and OpenMS FileInfo counts 15,977 CID
  activations on each export (0 before).
- **An exported chromatogram's precursor keeps its isolation window.** The reader looked the
  window's columns up in an empty column mapping. Every SRM/SIM trace was exported with a window of
  target 0 and no activation: all 201 traces of the Agilent 6490 corpus file `PC_Allan1`, all 4 of
  pwiz's `MRM Neg C5`, and `tiny.pwiz.1.1`'s selected ion current trace (456.7). An SRM trace's
  product (Q3) window is still not stored in the archive, so it is still not exported.
- **Summed TIC and base-peak chromatograms are in time order.** The mzML writer sums them in
  spectrum order, so a run whose spectra are not in time order got an unsorted time array
  (`tiny.pwiz.1.1`'s base-peak trace: 5.8905, 5.9905, 0.0, 0.7008 min). This happened on every `--to
  mzml` lane, the Agilent profile lane included, and on the export of an archive that holds no
  chromatogram of that kind. An archive's stored chromatograms go across as stored, as they have
  since 0.12.4.
- **A chromatogram's polarity reaches the mzML.** mzdata's writer writes none, so `negative scan`
  was dropped from every SRM trace of a negative-mode run on both routes (all 4 of `MRM Neg C5`).
  The reader also read a null chromatogram polarity from the value slot under it, which would have
  made a TIC beside a negative trace negative.
- **1/K0 is MS:1002815 `inverse reduced ion mobility`, once.** An archive's export:
  - named every selected ion's and scan's 1/K0 `inverse reduced ion mobility drift time`, a label
    PSI-MS does not have (15,977 selected ions of 2485);
  - stated a `--no-ims-compact` archive's scan 1/K0 twice (15,977 of 16,377 scans);
  - stated every spectrum's `scan start time` a second time at the spectrum level.

  That copy is now dropped. On a scan without a time it becomes the scan's time, converted from its
  own unit.
- **timsTOF frames store their ion injection time and scan window.** An ims-compact archive stored
  neither, on the native and the `--bruker-sdk` lane, and so did the SDK lane's `--no-ims-compact`
  frames. Their export stated `ion injection time 0` and no scan window on all 3,994 frames of 2485,
  where the `.d`'s export states 165.957 ms and 99.99–1700 m/z. `Frames.AccumulationTime` and the
  run's `MzAcqRangeLower`/`MzAcqRangeUpper` are stored now. For an otofControl acquisition the range
  is widened by 5 Th as timsrust widens it, which gives 94.99–1705 on MSV000092457's 13373.d on
  every lane. This adds 111 bytes to 2485's 118.7 MB archive, and the validator passes it as before.
  The `--bruker-sdk` half is not yet confirmed against `timsdata`.
- **A timsTOF `.d` copied from a Mac to NTFS, exFAT or SMB now names its AppleDouble companion
  instead of failing with "file is not a database".**
  - What was wrong: copying a `.d` that way leaves a 163-byte `._*` file of Finder metadata beside
    every file. timsrust 0.4.1 opens the first entry whose name *ends with* `analysis.tdf` /
    `analysis.tdf_bin`. NTFS and APFS list `._analysis.tdf` first, so the default lane,
    `--no-ims-compact`, `--to mzml` and inspection all read the companion and failed without naming
    the cause. `--bruker-sdk` converted the same copy (2485.d on the box).
  - What happens now: each of these lanes reads the directory listing in the order timsrust walks
    it.
    - A companion timsrust would take is refused before the open, with the file and the fix named:
      remove the `._*` files (on a Mac, copy the `.d` to APFS instead), or use `--bruker-sdk`.
    - A companion listed after its file, as on a fresh copy onto exFAT, is never reached. That `.d`
      converts as before, with a warning. On PXD059079 2486.d every Parquet member equals the APFS
      conversion.
    - On a Mac, macOS writes `._analysis.tdf` into a `.d` on exFAT as soon as timsrust opens the
      database read-write. A failed open now names a companion that appeared that way.
  - The converter never deletes anything.
- **Embedded vendor side-files now leave out AppleDouble `._*` companions.** The preserve-by-default
  catch-all embedded every `._*` file, and a signal file's companion (`._FUNC001.DAT`) survived even
  when that file itself was dropped. A fresh exFAT copy of 2486.d embedded 23 `vendor/._*` files; it
  now embeds none. They are recorded in `vendor_files`, and `--aux '._*=embed'` keeps them. No
  corpus unit holds a `._*` file outside `__MACOSX`, so no published archive changes.
- **Oversized row groups no longer encode one at a time.** The parallel peak encoder admitted a group
  larger than its in-flight budget only once nothing else was in flight, so a run of them encoded on
  one core (2 h 20 min for PXD076703). A group is now charged at most the budget's per-thread share
  and encodes on its own worker. Memory in flight is at most `max(budget, threads × largest group)`;
  on a small host, `MZPC_ENCODE_THREADS` or `MZPC_ROW_GROUP_MB` bound it.
- **A filtered mzML export writes no dangling `spectrumRef`.** The archive → mzML export wrote a
  reference to every filtered-out parent (small.RAW `--ms-level 2`: 34 references to 14 absent MS1
  spectra) and kept a chromatogram precursor's id naming a spectrum it left out. It also opened the
  archive twice and parsed its index twice (each entity-type warning printed twice: 42 instead of 21
  on PXD059079 2485).
- **`--rt` cuts chromatograms whose time axis is float32**, as a PDA or DAD run's mzML stores them;
  through 0.16.0 they were copied whole with "no recognizable time axis". The column keeps its type
  and `number_of_data_points` follows: the corpus Waters PDA archive under `--rt 0.5-1.0` keeps 1,449
  of 4,344 points, the Agilent DAD archive under `--rt 1-2` 272 of 950.
- **imzML: the obsolete integer type terms `IMS:1000141` / `IMS:1000142` no longer panic.** An
  imzML typing a binary array with the imaging vocabulary's "32-bit integer" / "64-bit integer"
  panicked the writer ("not implemented: intensity_unknown_dc", no archive). They are read as
  `MS:1000519` / `MS:1000522`, the terms that replaced them, declared
  `imzml:obsolete-integer-type-as-psi-ms`; the archive equals the one the PSI-MS terms give. The
  mzML export reads them the same way, with a warning.
- **imzML/mzML: an m/z or intensity array without a known data type is an error, not a panic.**
  A centroid spectrum whose array states none of `MS:1000519/521/522/523` panicked the writer
  (exit 134, "A column was not visited: intensity_unknown_dc", a temp copy left behind), and the
  mzML export panicked in mzdata's writer. The conversion now stops with an error naming the
  spectrum and the array, on both lanes, and leaves no output. An empty array may still leave
  its type out.
- **imzML: `provenance.pixel_size` said `as stated` of a header that states no pixel size.** It
  now says `none stated`. A single value that cannot be tested has its own case, `one value,
  untestable`, and the detail names what the header lacks (it said "no pixel count and max
  dimension" of a header stating both counts).
- **imzML: a checksum or UUID made of decimal digits only was written as a number.** An MD5 of
  `000…0` became the integer 0 in `file_description`. The provenance values are written as the
  strings the header states.
- **Bruker MALDI: the beam-size fallback reads the table that holds it.** `BeamScanSizeX/Y` were
  selected from `MaldiFrameInfo`, but real files (schema 3.3 TSF, 3.5 TDF) keep them in
  `MaldiFrameLaserInfo`, referenced by `MaldiFrameInfo.LaserInfo`, so the fallback never fired. The
  lane now joins through `LaserInfo` (columns on `MaldiFrameInfo` still win where a schema has
  them); `BeamScan = 0` counts as unstated, and the rule is unchanged: every positioned frame, the
  same finite positive size. `bruker_maldi.beam_scan_size_source` names the table read. Both
  MSV000088438 runs state `BeamScan = 0` and keep their `.mis` pixel size (1000 µm); a copy
  without its `.mis` and with `BeamScan = 1` gets 20 × 20 µm.
- **Bruker MALDI: frames without a position are counted.** A frame with no `MaldiFrameInfo` row, or
  with a NULL `XIndexPos`/`YIndexPos`, got a null position silently. They are counted against
  `Frames`, written as `bruker_maldi.frames_without_position`, and warned about once. An empty
  frame (`NumPeaks = 0`) with a row keeps its pixel.
- **`--image`: the affine maps extents, not corner pixel centres.** The matrix was
  `a = (Nx−1)/(W−1), c = 1`; the profile defines image-pixel-centre (0-based) to MS-pixel-centre
  (1-based) with the image extent equal to the grid extent: `a = Nx/W`, `c = 0.5 + 0.5·Nx/W`, the
  same on y (28 × 24 pixels under an 8064 × 6048 image: `[0.0034722, 0, 0.501736, 0, 0.0039683,
  0.501984]`). Archives written earlier keep their matrix.
- **`--image` on a FlexImaging run writes no full-extent affine.** The grid of such a run is the
  bounding box of its regions and the photo covers the slide, so `assumed_full_extent` was off by
  up to 11 MS pixels on MSV000088438. When the archive's `bruker_maldi` block names a `.mis`, an
  image is embedded without `affine` and a warning says why — unless it is the sequence's own
  image, which the teach-point registration places (Added, D8).
- **An output whose extension names no format is refused.** `-o x.imzML`, or any other unknown
  extension, silently wrote a ZIP archive. Without `--to`, the output must end in `.mzpeak`,
  `.mzML` or `.mzML.gz` (any case); anything else exits 1 naming the two formats and writes
  nothing.
- **mzML export declares the imaging vocabulary and carries the header's lists.** An imaging
  export wrote its pixel positions as `cvRef="IMS"` (18 params on a 6-pixel imzML) under a
  `cvList` of MS and UO, had no `scanSettingsList`, and an archive's export had an empty
  `fileContent`. The export now declares `IMS`, pinned as the archive's `cv_list` has it, writes
  the scan settings (an imaging grid, an inclusion list), and states the archive's
  `file_description.contents`. The index offsets follow the longer header (175 MB bladder archive:
  header +932 bytes, 34,842 offsets valid, body byte-identical). An export with nothing to add is
  byte-identical to before.
- **mzML export of an imzML states the grid its archive states.** The direct lane applies the
  archive lane's scan-settings rules (pixel-size rule, unit accession against unit name, "one way"
  as flyback); each change is a warning, since an mzML has no `transformations` list. Without
  them mzdata resolved a unit by its name, and a pixel size in `UO:0000015` named "micrometer"
  would have been exported as a clean 50 µm. Both routes state the same scan settings on the five
  Thyra pixel-size files and the two imzML reference examples.
- **mzML export of a Waters imaging `.raw` declares `IMS` and states its fitted grid.** The native
  lane wrote the positions under a `cvList` of MS and UO and no grid (Windows lane; box check
  pending).
- **An archive's mzML export states the run the archive holds.** Through 0.17.0-rc.1 the export
  took the file content and the scan settings from the index and nothing else: one empty
  instrument configuration (`<componentList count="0">`, `<softwareRef ref=""/>`, neither
  schema-valid), the archive as the only source file, this tool as the only software, no sample —
  and the 976 FTMS scans of an LTQ-FT run named an `IC2` the export did not declare. It now carries
  the index's source files, samples, software, instrument configurations, processing history and
  run; the archive itself is still listed as a source file (`mzpeak_archive`, with its SHA-1), after
  the archive's own and never as the default, and a scan settings' `sourceFileRef` is kept where
  the file is listed. The processing chain runs through the steps the archive lanes recorded: the
  archive's default, its conversion, each filter as often as it ran, then the export. LTQ-FT
  (`mtab_BIOS_CRAM1620_1_072617_34`): `IC1` and `IC2` declared, 3,904 and 976 scans. Over 181
  corpus archives (exports capped at 3 spectra) every reference resolves and the header validates
  against the mzML 1.1 schema but for two cases the sources state themselves: an id shared by a
  source file and a software (UNIFI / waters_connect, 19 archives) and a component list without a
  source (3). The spectrum and chromatogram bodies are byte-identical to rc.1's on all 181.
- **Every mzML export states the run's id, start time and default source file.** mzdata's writer
  wrote `<run id="1">`, undated, with the first listed file as `defaultSourceFileRef` and the
  lowest configuration as the default, on every lane (pwiz's Agilent `MRM Neg C5`, acquired
  2006-09-10T02:11:56Z from `MSScan.bin`, came out as run `1` of `acqmethod.xml`). The header
  post-pass (`src/mzml_header.rs`) now rewrites the `<run>` start tag: the run's own id, its
  `startTimeStamp` (RFC 3339 for a zoned time; a clock the source states without a zone is written
  as stated, zone-less, where it was left out with a warning), the source's default source file and
  the run's default configuration. An id that is not an XML name is escaped as ProteoWizard escapes
  it (`_x00hh_` per byte: `MRM_x0020_Neg_x0020_C5`, `_x0032_0181203_Capan2_1`), for the run, source
  files, samples, software and scan settings and every reference to them; the mzML import lanes
  decode it again. Empty `<softwareRef ref=""/>` and `<componentList count="0">` are no longer
  written. Of 165 mzML/imzML corpus sources exported directly, 144 run tags equal the source's and
  21 gain a `defaultSourceFileRef` the source does not state.
- **The direct mzML/imzML → mzML export drops the references that name nothing.** It copied each
  reference as mzdata read it, where the archive lane repairs them (`src/mzml_refs.rs`): the 2,826
  scans of GBM `Test_P15_r2.imzML` named `IC2` under a list declaring `IC1` alone. The lane now
  runs the same check, with one warning: an entry mzdata skips for being self-closing is put back
  (a configuration only scans name is numbered ahead of them), a scan whose reference was dropped
  is written under the run's default configuration, a run default names its list's first entry,
  and a processing method whose software is unknown names a declared `software_not_stated`. An
  archive's export does the same for a scan the archive stores without a configuration: its reader
  hands the null over as configuration 0, so such a scan was `IC1` whatever the run's default.
- **Software and processing ids stay unique across round trips.** Converting this tool's own mzML
  back wrote two `software_list` entries with the id `mzpeak-convert`, a second filter a second
  `mzpeak_convert_filter`, and the filter step named a software entry of the version that wrote
  the archive, not the one that ran. Each version of the tool is now listed once (`mzpeak-convert`,
  `mzpeak-convert_2`), a repeated step is numbered (`mzpeak_convert_conversion_2`,
  `mzpeak_convert_filter_2`, `mzpeak_convert_to_mzml_2`), and the filter step references the
  software entry of the running version. The filter step is recorded in `mzpeak_index.json` only:
  the Parquet footers keep the conversion's lists in rewritten and copied facets alike (manual
  §4.2).
- **An mzML export states nothing that neither its source nor its archive states.** mzdata's writer
  prints a polarity, a `scan start time`, an `ion injection time`, a `peak intensity` and a
  `collision energy` for every spectrum: `positive scan` and 0 where its model holds none. On both
  routes (`raw -o x.mzML` and `x.mzpeak -o x.mzML`) the negative-mode imaging run
  `180817_NEG_Thaliana_Leaf_bottom_1_0841` was exported as 1,196 positive scans acquired at 0 min,
  ProteoWizard's `swath.api-sample-centroid` gained 201 injection times and 186 peak intensities of
  0 it does not state, and the SRM run `LD401_001fmol_r1` 9,600 zeros of each of the three terms
  where its archive holds nulls. Now a spectrum of unknown polarity gets no polarity term (one
  warning for the run instead of one per spectrum), and a 0 of the four other terms is written only
  where it is a stated value: a vendor reader's or an archive's start time, and whatever an mzML or
  imzML writes itself, in a `cvParam` or through a param group. 138 ProteoWizard mzML files,
  direct export: the counts of all five terms equal the source's in 138 of 138. 153 archives: no 0
  of the three terms in 69,448 spectra. An imaging archive whose marker says its source stated no
  time is exported without `scan start time`. Left: the export of any other archive still writes
  the 0 it stores for a scan whose source stated no time (8 scans in 4 of those 138 files).
- **The direct mzML/imzML → mzML export writes the source's arrays.** It wrote mzdata's peak list
  for a centroid spectrum, m/z and a 32-bit intensity, and dropped every other array: all 15
  `mean inverse reduced ion mobility array`s of ProteoWizard's
  `Hela_QC_PASEF_Slot1-first-6-frames-combineIMS-centroid.mzML`, and 64-bit intensities were
  narrowed to 32 bits. Every array is now written in the source's data type and order, bit-equal
  to the source in 138 of 138 files. A source with 64-bit or 32-bit arrays that pack worse exports
  larger and slower than before: a 182 MB ion-trap mzML 171.7 → 179.9 MB and 7.6 → 11.1 s, an
  imzML with 32-bit m/z 294.0 → 314.6 MB.
- **Arrays of length 0 are written empty and uncompressed.** The writer compressed them, and the
  zlib stream of nothing (`eNoDAAAAAAE=`) fails to inflate to an integer array in OpenMS 3.5: the
  exports of five corpus archives that hold an empty chromatogram did not load. Each such array is
  now `no compression`, `encodedLength="0"`, `<binary></binary>`, on every export path. All five
  load, and so do the exports of 153 of 153 small corpus archives.
- **An empty spectrum is schema-valid on both routes.** The direct Thermo export stated
  `lowest observed m/z` inf and `highest observed m/z` -inf (570 values on the 285 empty scans of
  `SZB8102938.RAW`) and the archive's export wrote `<binaryDataArrayList count="0">`. Both now
  write an m/z and an intensity array of length 0 and no observed range.
- **No list the mzML 1.1.0 schema does not have.** No spectrum gets `<precursorList count="0">`,
  no precursor `<selectedIonList count="0">`; a chromatogram holds its `<precursor>` and
  `<product>` directly; a run without a chromatogram has no `<chromatogramList>` and no
  chromatogram index.
- **The index and the checksum of an mzML export are true.** Every `<offset>` pointed at the line
  break 9 bytes before its element and `<fileChecksum>` matched no export. Each offset is now the
  position of its `<spectrum>` or `<chromatogram>` start tag, `<indexListOffset>` that of
  `<indexList>`, and the checksum the SHA-1 of the file up to and including the `<fileChecksum>`
  start tag: 70,989 of 70,989 offsets and 153 of 153 checksums across the small corpus archives.
- **A header value that reads as NaN or infinity no longer aborts the conversion.** The vendored
  writer unwrapped the JSON conversion of every float, and JSON has neither: a cvParam or userParam
  whose text is `NaN` or `Inf`, or a digest of digits with an exponent beyond a 64-bit float
  (`…e99999`), ended the run with exit 134 and no archive, on 0.16.0 and 0.17.0-rc.1 alike. Such a
  value is stored as the string Rust prints for it (`NaN`, `inf`, `-inf`).
- **A source file's checksum stays the text the header states.** mzdata types a value by trial
  parse, so a SHA-1 (`MS:1000569`), MD5 (`MS:1000568`) or SHA-256 (`MS:1003151`) of decimal digits
  became a number (`…0123` as 123; ProteoWizard's `tiny.pwiz` example as 1.2345678901234568e39). The
  lane reads the text back from the header, on the archive lanes and in the direct mzML export.
- **An mzML or imzML run `startTimeStamp` without a UTC offset is kept.** mzdata dropped it with an
  ERROR line, and the archive stated no acquisition time (five corpus imzML units:
  Example_Continuous, Example_Processed, both copies of the PXD001283 bladder, DESI 120TopL). It is
  now the `acquisition_time` block the Waters and SciEX lanes write for an unzoned clock (`source`:
  `mzML run startTimeStamp` / `imzML run startTimeStamp`). An offset without its colon (`+0200`) is
  read as the offset it is; text that is not read as a date-time is kept as `stated`.
- **A device trace keeps its unit, and an ion current keeps its intensity.** ProteoWizard writes a
  pump pressure, flow rate, temperature or solvent percentage as an `intensity array` in that unit;
  it went into the `intensity` column, declared in detector counts, and both mzML exports stated
  counts (49 chromatograms of 12 corpus mzML files). A value that is no intensity is now stored as
  the native Bruker lanes store the same traces — the chromatogram's pressure, flow-rate or
  temperature array, otherwise a non-standard array named after the chromatogram, in its unit — and
  exported so. An intensity in counts per second or percent of base peak, and the array of a TIC,
  base-peak, SIC, SIM or SRM chromatogram in any unit, stays the intensity; the stated unit's
  accession is the chromatogram parameter `intensity array unit`, declared as
  `mzml:chromatogram-intensity-unit-as-parameter`. A unit mzdata has no name for, which read as no
  unit at all, is read back from the source and kept the same way. The facet keeps its `intensity`
  column when the source's first chromatograms are all device traces.
- **A Thermo run without MS1 names no precursor spectrum.** mzdata named scan 1 as the precursor
  spectrum of every scan, scan 1 included (PXD057269 LD401: 9,600 of 9,600 rows). A reference to the
  spectrum itself, or to one whose MS level is not below the child's, is cleared and declared
  (`thermo:invalid-precursor-reference-dropped`); `--to mzml` writes no `spectrumRef` and warns.
- **A spectrum's `sourceFileRef` is stored.** mzdata does not read the attribute; the DESI ColAd
  imzML's 17,820 spectra lost their link to its 135 raw line files. It is the spectrum parameter
  `sourceFileRef` and a userParam in both mzML exports; one that names no listed source file is
  dropped under `mzml:dangling-reference-dropped`.
- **A source's processing method gains no term it does not state.** Every source method was given
  `file format conversion` (`MS:1000530`). The term is now added only to a method that states no
  child of `MS:1000452` data transformation, which the spec's `processingmethod_must` rule requires;
  the conversion's own method states it itself.
- **An mzML or imzML that states no scan start time gets no synthesized TIC or base-peak
  chromatogram.** Every point sat at time 0 (LA-ESI `Thaliana`: 1,196 points; the PXD001283 bladder:
  34,840). `provenance.time` of an imaging run says `stated on N of M spectra; the others are stored
  as 0` when only some spectra state one.
- **An `.ibd` that does not begin with the imzML's UUID is recorded.** The mismatch was one line of
  mzdata's log. `provenance.ibd_uuid` is `verified`, `mismatch` or `not stated`, a mismatch adds
  `ibd_uuid_found` and declares `imzml:ibd-uuid-mismatch`; the conversion goes on.
- **`metadata.imaging.pixel_size_um` is in micrometres whatever length unit the imzML states**,
  converted from nanometres, millimetres or centimetres (the scan settings keep the stated unit); x
  and y of which one is zero or negative are dropped and declared (`imzml:pixel-size-dropped`).
- **An input path that does not exist is reported as missing** (`error: input <path>: No such file
  or directory`, exit 1); a missing `.raw` used to reach the Thermo reader and was reported as a
  missing .NET framework.
- **`fidelity` read "not measured" for `bruker:mz-calibrant-omitted`** although
  `ims_calibration.max_error_ppm` of the same index states the bound. The entry now carries it,
  with its share of the largest stored m/z (SBA415: 0.655716 ppm). The bound is the largest
  calibrant correction at 2,001 evenly spaced m/z over the calibrant range, and the manual says so.
- **Manual**: the sentence that an empty `transformations` list means the signal is stored as
  handed over now names the entries it depends on; `grid-encode:mz` and
  `grid-encode:mz,ion_mobility` are in the vocabulary table.
- **The cost of chunk bounds without the dictionary, where bounds repeat, re-measured** against
  0.16.0 (values identical): QC01's centroid facet +0.06 % (50,603,257 → 50,633,270 bytes, the
  bounds +25 % and +27 %), ltpmsi-chilli +0.16 % (168,621,970 → 168,886,758, bounds +55–57 %),
  and most on a small facet: pwiz's ImsSynth_Chrom, 291 KB in 7,341 chunk rows, +1.67 %. The
  0.17.0-rc.1 notes gave +0.05 % and +0.10 %.

(Note for the owner, not changelog text: the `--bruker-sdk` clause in "ims-compact window limits" is
true only once commit dfba0fc has been built and run on Windows or Linux; drop the clause if that
commit is reverted.)
- **Native SciEX runs with an empty spectrum convert again.** The vendored grid code unwrapped the
  m/z range of an empty array (`grid.rs`), so since 0.14.0 the native lane panicked on any `.wiff`
  holding an empty spectrum and the box harness shipped the msconvert fallback, which is larger and
  drops those spectra. Four corpus units: PXD071869 `08_SWATH_1E_1H` (native 1.93 GB, fallback
  2.57 GB), PXD053710 Exposome zSWATH, PXD065872 Ozaki SWATH and MSV000095995 `MRM_03` (fallback:
  6,856 of 23,646 spectra). An empty array now gets no grid model, as an empty peak list does.
- **An archive's 64-bit peak intensities are exported as stored, and its integer intensities with
  every value.** The export of a `--lossless` archive narrowed 64-bit floats to 32 bits (15.1 came
  out as 15.100000381) with nothing declared; a peak facet with a float64 intensity column is now
  exported from the facet's arrays. An archive's 32- and 64-bit integer intensities — a spectrum's
  and a chromatogram's — are exported as 64-bit floats (exact for every 32-bit integer and every
  64-bit one below 2^53; the run warns with a count of any beyond). Through 0.17.0-rc.2 a peak
  facet's integers went through the reader's 32-bit float peak list, which changed every value
  above 2^24 silently (80,299,922 → 80,299,920), and a profile or chromatogram facet's were written
  as integers, which OpenMS 3.5 refuses (`Encoding intensity array as integer is not allowed`; a
  chromatogram's it decodes as empty and refuses over the length). A `--lossless` archive of a
  float32-m/z source now exports float32 m/z, bit-exact to the source. A spectrum without a point
  gets arrays of length 0 in the types a spectrum of its kind with points is written in.
- **A spectrum's type term is written once per spectrum** (any child of MS:1000559, 19 terms) on
  both routes: rc.2 wrote `SRM spectrum` ×2 directly and ×3 from an archive, and `MS1 spectrum` ×2
  on an ms-level-0 imzML pixel.
- **The mzML exports agree on a run that states no times.** No summed TIC/BPC is written over
  spectra without a time on either route; a spectrum `sourceFileRef` resolves in an archive's export
  and is dropped and counted on the direct lane when it names no listed file; a dangling
  `dataProcessingRef` on an array is cleared on the direct lane.
- **The intensity column takes a type that holds every sampled type** (owner decision D12). A
  facet has one intensity column, typed from the spectra the writer samples before the first is
  written; the builder's collision rule kept the "wider" of two sampled types, which ties int32
  with float32 and int64 with float64, so the first sampled spectrum's type survived and every
  later value of another type was cast into it: 40,000 of 80,000 floats of a generated file (int32
  counts first, 64-bit floats above 2^31 later) were stored as the int32 maximum, declared since
  rc.2 as `intensity-type-narrowing`. The column now holds both sampled types — both integer widths
  → int64, both float widths → float64, an integer type beside a float type → float64; a file of
  one type keeps it — and the declaration stays the backstop for a switch after the sampled
  spectra.
- **An intensity array of another type than the column's is cast into it, in both layouts, and a
  value out of an integer column's range is clamped.** The chunked layout routed a float array of
  another width onto its column but filed an integer one in the spectrum's `auxiliary_arrays` with
  the facet row left empty ("BUG: signal array ... spilled" in the log); the point layout cast with
  arrow's safe cast, which stored a NULL for every value the column does not hold, and the reader
  takes an all-null intensity list as absent — the mzML export of such an archive wrote the spectrum
  with an m/z array and no intensity array. Both layouts now cast the array into the column and
  saturate at an integer column's range, count the values that differ (`intensity_values_narrowed`,
  `intensity_values_rounded`) and declare them (`intensity-type-narrowing`,
  `intensity-f32-rounding`). Generated mzML, 200 spectra of 300 points switching after the 160th
  to 64-bit integers above 2^31,
  below −2^31, or 64-bit floats above 2^31, under an int32 column: 12,000 of 60,000 values clamped
  and 0 nulls in either layout (through rc.2: 12,000 values missing from the chunked facet, 12,000
  nulls in the point one); the export carries every intensity array.
- **The peak facet's intensity column is typed from the spectra it stores.** Its schema was sampled
  from every sampled spectrum, a profile one's arrays included although the writer stores those in
  `spectra_data`, so a 64-bit profile spectrum typed the peak column float64 for a run whose
  centroid spectra reach it as float32 peak-set values: larger and no more exact — through rc.2
  whenever a profile spectrum came first among the sampled ones (MFA381, D2_Nat_2), and with the
  sampled types merging whenever one was sampled at all. The sampler now leaves out a spectrum the
  write path routes to the data facet alone (profile or unknown continuity without a centroid peak
  set); a file of more than 50 spectra whose five sampled ones are all profile gives the facet the
  columns a peak set fills, a float64 m/z and a float32 intensity. Default flags: MFA381 310,798,351
  → 309,853,540 B (−0.30 %), D2_Nat_2 304,216,418 → 303,353,531 B (−0.28 %), the peak column double
  → float with every decoded value equal; four other mzML, six imzML, a timsTOF `.d` and a MALDI TSF
  `.d` byte-identical.

### Documentation

- Bruker's baf2sql library creates its `analysis.sqlite` cache inside a BAF `.d` that has none; the
  module docs and the user manual state this exception instead of claiming a conversion writes
  nothing into the `.d`.
- The manual lists what an mzML or imzML conversion keeps as stated and what it does not carry (§8):
  `fileDescription/<contact>` is dropped unless `--keep-contact` (Added); a spectrum's `spotID`, and
  a scan's or precursor's `sourceFileRef` / `externalSpectrumID` are not carried. It describes the
  chromatogram facet's placeholder row (§7) and where an archive export's `sourceFileRef` ids
  resolve (§4.1).
- §4.1 'Different by design', from the second corpus audit: per-spectrum values mzdata holds as
  32-bit floats (scan window limits, isolation window target/offsets, collision energy, selected-ion
  intensity) come back within ~1e-7 relative on both routes; the direct export drops
  `isolationWindow`/`scanWindow` userParams, the unit UO:0000324 and a unit spelled by a name mzdata
  does not know; the export of an ims-compact diaPASEF archive writes no precursor `spectrumRef`
  (`precursor_index` stays null by the 2026-09-03 decision) where the `.d` export does; mzdata logs
  an ERROR for a zone-less imzML `startTimeStamp` though the clock is kept. §8: the HUPO Python
  reference reader fails on multi-precursor spectra without a parent and on the time column.
  docs/PLATFORM_SUPPORT.md: the native Agilent lane's m/z goes through the sample-based choice.

## [0.16.0] — 2026-09-30

**Output change (imaging).** Imaging archives follow the imaging profile (HUPO-PSI/mzPeak-specification#24):
the position columns are renamed from `opt_IMS_1000050_position_x` / `…_y` / `…_z` to `position_x` /
`position_y` / `position_z`, and every detected imaging run carries the `metadata.imaging` marker.
Bruker MALDI runs gain pixel positions, counted from 1; imzML archives gain their file provenance in
`file_description` and, where the header needed it, a checked pixel size. The IMS vocabulary entry
names a pinned commit. Readers that look for the old column names (mzPeakValidator ≤ 0.9.22, the
viewer) need their update. Waters MALDI/DESI runs gain pixel positions fitted to their laser
positions. Also: archives rewritten from an `.mzpeak` carry correct member checksums again, the `MZP`
vocabulary entry names a fixed snapshot (tag `mzp-cv-0.2.0`), and a conversion no longer logs two
spurious vocabulary ERROR lines.

### Added

- **Bruker MALDI imaging positions** (HUPO-PSI/mzPeak-specification#23). A timsTOF fleX run converted
  straight from the `.d` had no pixel positions, so the image could not be rebuilt. `MaldiFrameInfo`
  (`XIndexPos`, `YIndexPos`) now becomes the same `IMS:1000050/51` position columns the imzML path
  writes, on the TSF lane and every TDF lane (ims-compact native and SDK, `--no-ims-compact`), with the
  IMS vocabulary. Bruker's indices are absolute on the target; they are shifted so the run's smallest
  is 1 (declared `bruker:raster-index-shifted-to-base-1`; the constant subtracted is
  `metadata.imaging.position_offset`, as the imaging profile has it), and the grid —
  `IMS:1000042/43` pixel counts, and with a pixel size the max dimension `IMS:1000044/45` — is written.
  A `bruker_maldi` index block keeps regions, raw index ranges and beam scan size; the beam scan size
  is written as the pixel size and declared (`bruker:pixel-size-from-beam-scan-size`), as the `.mis`
  raster step is not part of the `.d`.
- **Imaging detection and the `metadata.imaging` marker.** One detector decides which runs are imaging:
  imzML always, a Bruker `.d` with `MaldiFrameInfo` positions, and any other input whose spectra state
  `IMS:1000050/51` (so an imaging archive exported to mzML converts back as imaging). Each gets the
  imaging profile's `metadata.imaging` block — `is_imaging`, `coordinate_base: 1`, `pixel_count`,
  `pixel_size_um` and a `provenance` record — without `--image`, which now adds its `images[]` to that
  block instead of replacing it (and takes the grid from it, so `--image` works on a MALDI `.d` through
  `--no-ims-compact`). An input with positions but no pixel counts gets them from its largest
  positions (`imaging:pixel-count-from-positions`).
- **imzML pixel-size check** by the issue author's rule: x and y with a unit are kept; without a unit,
  micrometre is assumed; a single value is an area when `√value × count = extent` (its square root is
  written) and a length when `value × count = extent`; anything else is dropped. Every action is a
  `transformations` entry (`imzml:pixel-size-unit-assumed-um`, `-area-to-length`, `-dropped`) and a row
  of the new `imaging_pixel_size` index block, which also reports unit accessions that disagree with
  their unit names (`imzml:unit-accession-replaced-by-name` when the unit written is not the stated
  accession).
- imzML position z (`IMS:1000052`) gets a column when the file states one.
- **Bruker pixel size from the FlexImaging `.mis`.** The `<stem>.mis` beside the `.d` gives each
  region's raster step and name (`RegionNumber` n is the n-th `<Area>`, checked against timsControl's
  poslog and flexImaging's spot list on MassIVE MSV000088438). The step is the pixel size when every
  acquired region shares it; regions on different steps get none; without a `.mis` the beam scan size
  stays the declared fallback. Region names and steps are in `bruker_maldi.regions`.
- **Waters imaging positions** (MALDI / DESI, native lane). MassLynx states each scan's laser aim
  position in mm; a grid is fitted (step = the most common gap, every position within a quarter step)
  and each spectrum gets its grid index, declared `waters:laser-position-fitted-to-grid`, with the fit
  in a `waters_imaging` block and the step as the pixel size. Checked on MetaboLights MTBLS14771 (Xevo
  MRT DESI, 10,712 scans on 104 × 103 pixels of 100 µm): every scan lands on the pixel Waters HDI
  gives it.

### Fixed

- **A conversion wrote into the raw data folder.** A read-only SQLite open of a WAL-mode database — a
  Bruker MALDI `analysis.tsf` — created `analysis.tsf-shm` / `-wal` beside it and left them there.
  Every vendor database is now opened with `immutable=1`. A `-wal` the acquisition software left
  non-empty holds committed rows an immutable open would skip, and a read-only open in place creates
  the `-shm` and never removes it: the database and its WAL are copied into a private scratch
  directory, read into memory from there, and the scratch directory is removed. (timsrust 0.4.1
  opens the TDF read-write and mzdata's TDF reader read-only but not immutable; not covered.)
- **Rewritten archives carried stale checksums** (the `.mzpeak → .mzpeak` lane: `--rt`, `--ms-level`,
  `--drop-aux`, `--image`/`--sdrf` injection). Every Parquet member is re-encoded, but kept the
  source's SHA-512 in the index: 9 of 12 members of a filtered MALDI archive failed conformance.md's
  integrity check. The rewritten bytes are hashed now. (mzPeakValidator does not check member
  checksums, so it passed those archives.)
- **The imzML UUID was re-spelled.** It was written from mzdata's parse, so `686ec248…` became
  `{686EC248-…}` without a declaration (fidelity level L0 keeps the identifier as stated). Storage
  mode, UUID and `.ibd` checksum are now copied from the header exactly as it states them.
- **Image members are listed as the imaging profile has them**: `entity_type` `image`, `data_kind`
  `other` (was `proprietary`).
- **imzML file provenance was dropped.** Storage mode (`IMS:1000030/31`), UUID (`IMS:1000080`) and the
  `.ibd` checksum (`IMS:1000090/91/92`) are consumed by mzdata and never reached `file_description`;
  they are written back.
- The obsolete imzML scan term "one way" (`IMS:1000411`) is written as flyback (`IMS:1000413`), its
  stated replacement, and declared (`imzml:one-way-as-flyback`).
- **Two spurious ERROR lines on every conversion** (since 0.14.0): "Error while initializing MS
  vocabulary database: CV cache file could not be openend" / "Default path does not exist". The vendored
  writer asked mzdata for the PSI-MS vocabulary, which looks for an on-disk cache first and falls back
  to its embedded copy. The converter now loads the embedded copy at start-up, so nothing is logged and
  the vocabulary is always the one the binary was built with.

### Changed

- **Position columns renamed** to the imaging profile's `position_x` / `position_y` / `position_z`
  (were the inflected `opt_IMS_1000050_position_x` / `opt_IMS_1000051_position_y` /
  `opt_IMS_1000052_position_z`); the column mapping still names each `IMS` term.
- The IMS vocabulary entry points at `imzML/imzML@2c28b05` instead of `master`, which changed in 2022
  while still calling itself 1.1.0.
- **The MZP vocabulary is a fixed snapshot**: `cv/mzpeak.obo` is version 0.2.0 (it grew from 5 to 10
  terms as "0.1.0") and the `cv_list` entry names the tag `mzp-cv-0.2.0` instead of `main`
  (conformance.md: a `uri` that identifies a fixed release or snapshot). A test fails when the file
  changes without a version bump.
- **The base-1 shift is recorded as `metadata.imaging.position_offset`** — the constant subtracted
  from each source index (smallest index − 1), as the imaging profile has it — instead of
  `provenance.origin`; the smallest index stays in `bruker_maldi.origin`.

## [0.15.0] — 2026-09-29

**Output change (native Waters lane).** Each data-facet column is written under the encoding a
pre-scan of the run measured smallest, instead of fixed encodings.

### Added

- **Encoding pre-scan (native Waters `.raw`).** Before the run is written, a sample (four stretches
  of consecutive spectra, up to 64 spectra or 2 M points each) is written once per trial through
  the same writer; each column keeps its smallest arm. Arms: m/z as lossless delta chunks under
  dictionary, byte-stream split or plain encoding, or numpress-linear (not under `--no-numpress`);
  intensity as float32 or — when every sampled value is an integer in int32 range — the same values
  as int32 (MS:1000519), each under byte-stream split or dictionary; ion mobility under dictionary,
  byte-stream split or plain. A tie keeps the writer default. The `encoding_prescan` index block
  records the sample, every arm's bytes and the choice. A later spectrum int32 cannot hold exactly
  makes the conversion write the run again with the smallest float32 arm (`int32_fallback` in the
  block). `MZPC_ENCODING_PRESCAN=0` keeps the fixed encodings. USER_MANUAL §8, §10.
- Vendored writer: `DataColumnEncodings` / `MzPeakWriterBuilder::data_column_encodings`, per-role
  encoding overrides (m/z chunk values, intensity, ion mobility) applied after the writer's own
  rules — the `WriterProperties` hook proposed upstream. Default: no override, bytes unchanged.

## [0.14.0] — 2026-09-24

**Output change (data facets of every grid lane, timsTOF included).** The converter's own point-layout grid — an
integer `tof_index` column tagged `MS:1003824`/`MS:1003825` with `mzpeak:transform_params`,
per-spectrum `tof_c0`/`tof_c1` columns and `tof_calibration` / `mz_calibration` index blocks, written
since 0.9 by the mzML `--tof-grid` lane, the native SCIEX lane, the Shimadzu `.lcd` lane,
`--agilent-grid` and (as the Int64 lattice) the generic mzML lane on lattice input — is retired for
the reference implementation's **chunk grid** (vendoring exit, item 1; owner decision 2026-09-23:
converge on upstream). Every such archive changes layout; archives of the old layout still read
(the vendored reader keeps that decode path for this release). Details under **Changed**.

**Output change (metadata facets, every archive).** The vendored reference implementation is
re-based on upstream `mobiusklein/mzpeak_prototyping@eb08ba0` (18 commits: term markers, SHA512
file-index checksums, index-range queries, the grid encoding and its `GridPolicy`, the #34 fix), and
mzdata moves to 0.67.1. Every DATA facet is byte-identical to 0.13.0 (verified on the mzML, imzML,
Thermo RAW and timsTOF lanes, every spectrum bit-identical through the reader); three METADATA
facets change shape:

- `spectra_metadata_precursors` / `chromatograms_metadata_precursors`: the `activation` struct gains
  `dissociation_method` (a CURIE string, e.g. `MS:1000133`) and `collision_energy` (float32, null
  when the source states none) as columns; both leave `activation.parameters`, which is now empty
  for the common case. −12 … −62 % on that facet.
- `spectra_metadata_scans.scan_start_time` is float64 (the exact minute value) instead of float32.
- `mzpeak_index.json`: every file entry carries a `checksum` (SHA512 of the member). Readers that
  ignore unknown keys are unaffected; `FileEntry` has no `deny_unknown_fields`.

### Changed

- **The sqrt-grid lanes write the reference implementation's chunk grid.** mzML `--tof-grid`, the
  native SCIEX `.wiff` lane and the Shimadzu `.lcd` profile facet now hand the writer the grid VALUES
  `(c0 + c1·k)²` as f64 m/z with the exact per-spectrum model attached to the array as the PSI-MS
  term `MS:1003825 [c0, c1, 1]` — mzdata's own parameter convention — and upstream's `GridPolicy`
  turns each spectrum back into the same integer bins (`round((√mz − c0)/c1) == k` on every point,
  measured on Blind/HEK): one `MS:1003826` chunk row per spectrum, `mz_grid {grid_type, parameters,
  indices}`, real m/z bounds; a spectrum that did not fit is a raw `MS:1000576` row with its exact
  f64 m/z. One chunk per spectrum (`GRID_CHUNK_TH`): −7.5 … +6 % against the point layout, where
  upstream's 50-Th default cost +13 … +30 %. A run-wide fit's anchor `c0²` can lie above a spectrum's
  lowest m/z; such a spectrum is re-anchored (`c0' = c0 + c1·k_min`) because upstream's `to_index`
  clamps negative indices to 0 silently — on the SWATH fixture 20 of 201 spectra would have lost
  their three lowest points to 57.076 Th. Verified against 0.13.0 through the reader: 201/201
  spectra, intensities exact, worst m/z difference 6.4e-10 ppm (the re-anchoring's rounding).
  `--agilent-grid` writes the same rows from the vendor's own bin ordinals; MassHunter's polynomial
  refinement (not a sqrt grid; up to ~7.5 ppm) rides verbatim in a new `agilent_calibration` index
  block (`calibrations`, the refined-m/z formula, `max_bare_grid_ppm`), selected per spectrum by an
  `agilent_calibration_id` parameter — the bare grid every reader decodes is what the reference
  reader decoded from the 0.13 archives too. The `transformations` entries are unchanged
  (`tof-grid:<ppm>ppm`, `shimadzu:span-trim`); the `tof_calibration` block, the `tof_index`
  columns and the MZP `tof_c0`/`tof_c1` columns of these lanes are gone (the timsTOF lanes keep
  theirs, item 2).
- **Fixed-point-lattice centroids take upstream's fitted linear grid.** The Int64 `point.tof_index`
  lattice (0.9.7–0.13: `k = round(m/z·scale)`, exact, with an `mz_calibration` block) is the one
  representation the chunk grid cannot hold — 2³² steps of 1e-9 Da is 4.29 Th per chunk (DIA
  20 ng +18.7 %, sparse Blind +126 %). When the probe centroids sit on a lattice (Shimadzu
  `MassHigh`, the LabSolutions mzML export), the peaks facet is now what upstream's
  `--peak-encoding grid` writes: 50-Th chunk-grid rows under a per-spectrum `MS:1003824` model
  fitted over 2³² slots of the spectrum's padded range and accepted only within 1e-6 Da (≤ 3e-7 Da
  in practice), declared as `grid-fit:1e-6Da` in `transformations`; −10.6 % against the lattice on
  DIA_Hela_20ng, −6.4 % on HEK, +56 % on the sparse Blind run. The native Shimadzu `.lcd` centroids
  take the same route; `MZPC_SHIMADZU_COARSE_MZ=1` is declared as `shimadzu:coarse-mz` instead of in
  a block. `--no-mz-lattice` / `MZPC_NO_MZ_LATTICE=1` keep the exact f64 m/z on every lane, as before.
  The summary columns are derived from the source arrays on both lanes and are identical with the
  grid on and off (`tests/mz_lattice_mzml.rs`).
- **The timsTOF ims-compact lanes write the chunk grid natively.** Both the native (timsrust) and
  the `--bruker-sdk` lane hand the writer each frame's m/z and 1/K0 evaluated through the vendor's
  own models — the frame's `MzCalibration` row as the reference implementation's `MS:9999002`
  7-parameter model at the frame's `T1`/`T2`, the `TimsCalibration` row as its `MS:9999001` model —
  attached to the arrays as Params, and upstream's `GridPolicy` turns them back into the integer TOF
  bins and scan numbers (`round(invert(convert(k))) == k` for every one of 2485.d's 636,031 bins,
  `src/bruker_native.rs`). The facet is 0.13.0's grid layout (`tof_encoding: grid`; the corpus
  archive's TOF bins reproduce frame for frame), now produced in one pass: the 0.12.x TOF-boundary
  layout (integer TOF bounds, `tof_chunk_values` deltas, the per-frame `opt_MZP_1000003_tof_c0` /
  `opt_MZP_1000004_tof_c1` columns and `ims_calibration.per_spectrum`), the flat point table of
  absolute bins (`--no-ims-chunked`) and the second-pass rewrite (`src/tdf_grid.rs`) are gone, and
  with them `--no-ims-grid`, `--ims-grid` and `--grid-encoding`. `--no-ims-chunked` now means one
  chunk per frame; the `--bruker-sdk` lane honours `--ims-chunked` / `--no-ims-chunked` /
  `--chunk-size` like the native one. `ims_calibration` says `exact: true` and keeps the two-point
  chord only under `chord`, as the model of a frame without a usable calibration row (an
  `MS:1003825` sqrt model); every frame carries the vendor model, `C2 ≠ 0` rows included. Two
  differences from the 0.13.0 rewrite: chunk boundaries are upstream's (real-m/z 50-Th bins on the
  vendor model rather than the 0.12.x chord bins — 127,811 chunk rows vs 127,869 on 2485, the same
  points per frame), and the chunk bounds keep Parquet's dictionary encoding like every other chunk
  facet (the rewrite byte-stream-split them). Under `--no-tims-recalibration` 1/K0 is stored as
  plain values (`ion_mobility_grid.column: null`) instead of falling back to the TOF layout.
- **Vendored `mzpeak_prototyping` re-based on upstream `eb08ba0`** (was `589d6e3`, 18 commits behind).
  Of our local delta, everything upstream had meanwhile done or made obsolete was dropped (our
  grid-decode module, the grid struct handling in the chunk readers, reader visitors made public,
  parquet-57 renames, an async-reader reversion, rustfmt churn); every bug fix and feature of ours
  was kept (`delta-categorization.md` in the 2026-09-23 vendor audit lists them). Two things worth
  knowing: grid index lists get byte-stream-split with the dictionary off (upstream requests
  `DELTA_BINARY_PACKED` but leaves the dictionary on, so its own files are dictionary-encoded; we
  measured DELTA at +21 % and BSS at −9.6 % on PXD059079 2485), and a stray `eprintln!` upstream
  left in the grid decode path is not carried. `src/tdf_grid.rs` now evaluates the timsTOF models
  through upstream's `TimsTofMzGrid2` / `TimsTofTimsLinearGrid2` (mzdata's own arithmetic); the
  2485 peaks facet is byte-identical to 0.13.0's.
- Dependencies refreshed (`cargo update`, 2026-09-24): 77 lockfile bumps within the existing pins
  (arrow/parquet sub-crates 59.2 → 59.3, clap 4.6.7, rayon/crossbeam, icu, …). `arrow`/`parquet`
  stay pinned at 59.1.0 (upstream mzpeak_prototyping pins 57; 60.0.0 exists and is a separate
  decision), `mzdata` at 0.67.1 (the latest release), upstream `mzpeak_prototyping` at `eb08ba0`
  (its head).
- **mzdata comes from crates.io again: `=0.67.1`** (with the `cv` feature upstream needs). The
  `[patch.crates-io]` git fork (`okohlbacher/mzdata@1d53971`, 0.66.6 plus the isolation-window
  reader fix) is gone — upstream released that fix as mobiusklein/mzdata#58 in 0.66.7.
  `tests/isolation_window_offset_order.rs` pins it against the released crate. 0.66.7 added
  `IsolationWindowState::NoIsolation` ("all ions were fragmented on purpose"); the vendored writer
  writes it as a window with null target and offsets, the same arm as `Unknown`, as upstream does.
  0.67.1 made `IsolationWindow`'s fields private: the lanes construct it with `IsolationWindow::new`.

### Removed

- The 0.12.x timsTOF TOF layout and its rewrite pass: `src/tdf_grid.rs`, `ims_chunked_peak_schema`,
  `tof_axis_field`, the exact per-frame pair machinery (`exact_tof_coeffs*`, `ExactTofSummary`,
  `add_exact_tof_params`, `TOF_C0_CURIE`/`TOF_C1_CURIE`), the flags `--no-ims-grid`, `--ims-grid`,
  `--grid-encoding` (config `no_ims_grid`). `tests/tdf_exact_tof_calibration.rs` now pins the grid
  rows against the vendor formula at each frame's own temperature instead of the pair columns.
- The point-layout grid writers: `tof_index_field`, `tof_index_peak_schema`, `tof_grid_block` and
  its `MzReconstruction`, the lattice half of `src/mz_lattice.rs` and `src/shimadzu_grid.rs`
  (`lattice_route`, `lattice_peak_schema`, `mz_calibration_block`), the `VendorHints` point-layout
  fields and the vendored writer's `write_spectrum_with_peak_arrays`; `tests/shimadzu_lattice_peaks.rs`
  (it pinned that layout). The detector (`fixed_point_lattice_scale`) and the vendor-lattice fits
  (`tof_grid.rs`, `shimadzu_grid::fit_spectrum`) stay: they are what makes the indices the vendor's
  own small integers rather than upstream's 2³²-slot spread (+52 … +94 % on profile facets).

### Fixed

- **timsTOF runs with a ModelType-2 m/z calibration were written with m/z an order of magnitude too
  low.** 0.13.0 (and mzdata 0.67.1's own TDF reader) read every `MzCalibration` row as ModelType 1.
  In a ModelType-2 row `C3`/`C4` repeat `C0`/`C2`, so they became a cubic term and an m/z shift: on
  the corpus's SBA415 timsTOF Pro run m/z 270.18 was stored as 21.03, chunk bounds included, with
  `ims_calibration.exact: true`. Reported by the mzPeak Viewer side (2026-09-26). The ModelType-2
  formula is now pinned against Bruker's library to 1e-9 ppm (ten SDK values from OpenTIMS's
  `test.d`, `tests/fixtures/tdf_modeltype2_sdk_golden.json`): the ModelType-1 quadratic on `C0`–`C2`
  minus a calibrant polynomial (`C8`…, `C7` coefficients) inside `[C5, C6]`, nothing outside. The
  reference implementation's `MS:9999002` model cannot express the polynomial, so a ModelType-2 run's
  rows carry the quadratic (`C3 = C4 = 0`; TOF bins exact) and the archive declares it:
  `exact: false`, `approximation`, `max_error_ppm` (0.66 ppm on SBA415) and
  `bruker:mz-calibrant-omitted`. A row of any other model type puts its frames on the chord
  (`bruker:mz-calibration-chord`). The mzdata lanes (`--no-ims-compact`, the fallback) switch mzdata's
  m/z model off for such files and read them on timsrust's chord, declared the same way. Only one of
  33 corpus TDFs is ModelType 2; its 0.13.0 archive must be reconverted (the published 0.12.5 one used
  the chord and is approximate, not wrong).
- **A data facet without a Parquet page index read back as empty spectra — exit 0, no error.** The
  vendored reader located a spectrum's rows only through the offset/column index that parquet-rs always
  writes; a facet from another writer (pyarrow omits it by default) made every lookup an empty row
  selection. The reader now falls back to one entry per row group built from the column-chunk
  statistics — every query stays correct, the pruning is just coarser. `tests/reader_without_page_index.rs`
  rewrites both facets of a small archive without the index and compares every spectrum.
- **`tools/box_convert.sh` silently dropped every manifest job after the first one that took the
  scp path.** `run_pool` feeds its loop from the manifest file, and a job over the 5 GiB S3 relay
  ceiling runs `scp`/`ssh`, which inherit that file as stdin and drain it; the loop then ends
  normally and reports `0 job(s) failed`. On 2026-09-23 the 8.6 GB PXD077098 unit sat 12th of 22 and
  the 10 jobs behind it were never dispatched. Jobs now get `</dev/null`. A corpus box pass that
  reports success with fewer archives than jobs is the signature of this bug.

## [0.13.0] — 2026-09-22

**Output change (Bruker TDF, ims-compact chunked layout — every timsTOF archive).** The peaks facet
moves to the **grid layout**; readers before this release cannot open it (the 0.12.x layout stays
readable). Every other archive is unchanged.

### Added

- **The grid layout for the timsTOF chunked facet** (`src/tdf_grid.rs`; the reference
  implementation's layout, mzpeak_prototyping `e62e18c`, Joshua Klein 2026-09-21): chunk bounds are
  REAL m/z, `mz_chunk_values` is null, `chunk_encoding` is `MS:1003826` (coordinate grid encoding),
  and each dimension's coordinates are integer grid indices in a struct column that also carries the
  model — `mz_grid {grid_type, parameters, indices}` with the frame's `MzCalibration` row as
  `[C0, 1e6/√(C1·cf), C2/cf, C3, C4, timebase, delay]` and `[first TOF bin, deltas…]`, and
  `mean_inverse_reduced_ion_mobility_grid` with the `TimsCalibration` row as `[C6, C7, offset, slope]`
  and the TIMS scan number. Both are registered in the array index as `chunk_transform` /
  `MS:1003826` with the decoded type. Consequences: an m/z range query prunes chunk rows by m/z
  (the TOF-bin bounds never matched a window), the run-wide chord and the `mzpeak:transform_params*`
  field metadata are gone from the facet, every frame is exact — including frames whose calibration
  row has `C2` or `C4`, which the per-frame `tof_c0`/`tof_c1` pair could not express and left on the
  chord — and the ion mobility column shrinks (scan numbers with byte-stream-split beat dictionary
  float64 by 7.5 %). Bounds are evaluated exactly as the reference implementation decodes
  (`mzdata::io::tdf::MzCalibrationModel2::convert_f64`, fused multiply-add and all), so a bound and
  the decoded value agree bit for bit across both readers. The `tof_c0`/`tof_c1` and
  `tdf_t1`/`tdf_t2`/`tdf_mz_calibration_id` spectra_metadata columns stay as provenance; the
  `ims_calibration` index block describes the new layout and no longer carries the chord.
  Implemented as a rewrite of the finished 0.12.x facet (the native lane converts, then rewrites its
  own output); `mzpeak-convert old.mzpeak -o new.mzpeak --ims-grid` upgrades an existing archive
  (needs the `vendor_tims_calibration` block, written since 0.12.5). `--no-ims-grid` keeps the 0.12.x
  layout, and so does `--no-tims-recalibration` (with a warning: timsrust's linear 1/K0 is not on the
  vendor's scan grid); `--grid-encoding plain` writes Parquet's default encodings instead of
  byte-stream-split.
  Measured on PXD059079 2485 (3,994 frames, 37.8 M points): peaks facet 115.9 MB → **112.4 MB
  (−3.0 %)**, plain 124.3 MB (+7.3 %); every TOF bin and intensity identical, m/z within 1.1e-9 ppm of
  the 0.12.5 archive through the reader and through the mzML export, 1/K0 within 2.2 ulp (the
  reference implementation's rational form vs the closed form). Validator: PASS, 0 warnings.
- **The vendored reader decodes grid rows** (`MS:1003826`; `grid.rs`): the four grid models of the
  reference implementation (linear, square-root, the two Bruker placeholders `MS:9999001/2`), the
  struct columns on the main axis (delta-coded indices) and on secondary arrays, in both chunk
  decoders and the range-scan path. Joshua Klein's `diaPASEF.grid.mzpeak` exports to mzML with the
  same 291,453 points as his reference file (intensities identical, m/z within 1 ulp).

### Fixed

- **The timsTOF ModelType-1 TOF→m/z evaluation was missing Bruker's `C4` term and the temperature
  scaling of `C2`.** `TdfMzCalibrationRow::tof_to_mz` computed `u²` where the vendor computes `u² − C4`
  (a constant m/z shift), and used `C2` where the vendor uses `C2/cf` with the same temperature factor as
  `C1`. Found by sampling the Bruker SDK on a file with `C4 = −0.068565` (mzdata's `diaPASEF.d`, via
  Joshua Klein's grid-encoding test files): 40–720 ppm, then 1e-4 ppm, now 1e-9 ppm. No archive changed:
  a row with `C2`, `C3` or `C4` never takes the exact per-frame pair and stays on the declared run-wide
  chord (the only corpus file with such a row is MSV000092457, row 2). What was wrong was the formula
  published in every timsTOF archive's `vendor_mz_calibration.model_type_1` — corrected — and its
  "verified" claim, which rested on goldens that all had `C4 = 0`. New fixture
  `tests/fixtures/tdf_diapasef_sdk_golden.json` and test
  `full_model_type_1_matches_the_vendor_sdk_on_a_c4_file`.
- **m/z range queries through the vendored reader (`extract_signal`, `query_peaks`) on grid-encoded
  archives.** They now return exactly the points of a full read filtered in memory; before, they
  returned nothing, the wrong points, or points without an m/z axis:
  - *point layout with an integer grid column beside an all-NULL `point.mz`* (Shimadzu, SCIEX,
    Agilent, the mzML lattice lane): **zero points for every gridded spectrum, silently.** The m/z
    predicate pushed into Parquet drops NULLs, the grid column was never projected, and on a facet
    with off-lattice spectra the m/z page index — built from the few pages that do hold real m/z —
    skipped every other page. Only off-lattice spectra survived.
  - *timsTOF `--no-ims-chunked`* (no m/z column at all): the m/z window was ignored; every point of
    the time slice came back, with `tof` and no m/z.
  - *timsTOF ims-chunked, the 0.12.x default* (`tof_chunk_*`, TOF-bin bounds): the window selected
    rows by comparing m/z with TOF bins and filtered points by comparing m/z with integer TOF values.
  The fix is decode-then-filter: on a grid facet the window is not pushed down; the grid column is
  projected, m/z is reconstructed per row with the same arithmetic as a full read (the spectrum's
  own `tof_c0`/`tof_c1` pair when it has one — loaded once, on the first such query — else the
  run-wide parameters; a row that carries real m/z keeps it), and the window is applied to the
  decoded points. Results carry index, m/z and the other arrays, as a non-grid facet's do; the grid
  column is consumed. The async reader is not built by the converter and is unchanged.
- **The chunk page index never existed.** The reader looked the m/z bounds columns up as
  `<path of the m/z entry>_chunk_start`, i.e. `chunk.mz_chunk_values_chunk_start`, which no archive
  has; the index stayed empty and m/z windows were never pruned at page level (the row predicate
  did all the work, correctly). The bounds are found through their own array-index entries now.
- **`RangeIndex` paired the start and end columns' pages by position** and applied the start page's
  row count. Two columns need not paginate alike: with 100 chunk rows, starts in one page and ends
  in two (rows 0–49 ending at 200, rows 50–99 at 1000), a query at m/z 500 was compared with
  [100, 200] and all 100 rows were skipped. Each column now gives its own conservative mask
  (`min(start) <= query.end`, `max(end) >= query.start`), the masks are intersected row-wise, and
  rows no page covers are kept. This also protects the chromatogram and wavelength chunk indices,
  which used the same code and were already live.

### Tests

- `tests/mz_range_queries.rs` and one more case in `tests/tof_grid_facets.rs`: a window query must
  equal the filtered full read bit for bit — on the sqrt-grid fixture (profile and peaks facets,
  gridded and off-lattice rows), the 1e-9 lattice fixture, a delta-chunked fixture, and the
  pagination example above. Three of them fail on the 0.12.5 reader. Corpus-gated (`#[ignore]`):
  the Shimadzu archive the defect was reported on, the chunked and the flat timsTOF form of
  PXD059079 2485, and a 70 MB Q Exactive archive on which the repaired page index prunes for real.

## [0.12.5] — 2026-09-15

**Output change (Shimadzu `.lcd`, native lane).** Every archive gains the vendor's own chromatograms
and the instrument's serial number; the glue ABI is 5 (rebuild `glue/shimadzu` with the binary).
**Output change (Bruker TDF, ims-compact).** Every stored 1/K0 moves onto the vendor's exact model
(by up to 1.7e-3 Vs·s/cm²), and the archive declares that model.

### Fixed

- **The timsTOF scan→1/K0 model is now the Bruker SDK's, exactly.** Since 0.9.6 the ims-compact lane
  evaluated the `TimsCalibration` ModelType-2 rational on a ramp `C2 + (C3−C2)(scan−C0)/(C1−C0)`
  with an offset anchored on `OneOverK0AcqRangeLower` — reverse-engineered to 1.4e-3 median /
  2.8e-3 worst against the SDK, never closer. Pairing the points of `--bruker-sdk` archives (which
  store the SDK's own 1/K0) with the native lane's exactly, one SDK value per scan, showed the SDK's
  curve is a three-parameter rational of the scan (residual 2e-15) and pinned the closed form:
  `W = C2 + (C3−C2)·(scan − C4 − C0)/C1`, `1/K0 = W/(C7 + C6·W)` — the ramp starts `C4 + C0` scans
  in (`C0 = 1` on every file seen), and there is no offset. mzdata 0.66's `TimsCalibrationModel2`,
  which the `--no-ims-compact` lane's signal arrays already went through, evaluates the same
  expression — the two lanes now agree on every point. It reproduces `tims_scannum_to_oneoverk0` to **6.7e-16** on every
  scan of all seven corpus timsTOF runs (PXD059079 2485, bruker-timstof-pro SBA415, MSV000099123
  8225, MSV000092457 13373, PXD078573 9629, PXD076703 2095, PXD079300 27806; timsControl 4.0.5 –
  6.2, `C6` of either sign), the three `CalibrationInfo` reference ions exactly, and does not move
  with `Frames.Pressure`. The old form was off by up to 1.7e-3 (one to three scan steps: 5.0e-4 on
  2485, 1.1e-3 on SBA415, 8.4e-4 on 8225, 1.7e-3 on 13373, 5.4e-4 on 9629, 8.9e-4 on 2095, 7.6e-4
  on 27806). `src/tims_mobility.rs`,
  `docs/tims_mobility_recalibration.rs` (reader-side reference) and the goldens in their tests
  carry the new model; `TimsMobilityCalibration::new` takes `(C0, C1, C2, C3, C4, C6, C7)` and no longer
  reads `OneOverK0AcqRangeLower`, whose nominal bounds are not the model's end values (SBA415:
  0.6012 / 1.6383 for a nominal 0.6 / 1.6 — the SDK agrees).
- **The archive declares the vendor's mobility model.** A `vendor_tims_calibration` index block
  beside `vendor_mz_calibration`: every `TimsCalibration` row verbatim, the nominal acquisition
  range, and the ModelType-2 expression the stored `mean_inverse_reduced_ion_mobility` evaluates —
  so a reader can go from a stored 1/K0 back to the vendor's scan coordinate without the SDK
  (before, the archive said nowhere how its 1/K0 was made).

- **The native Shimadzu lane stores the vendor's per-event TIC and base-peak chromatograms.** The
  glue read spectra, precursors, scan windows and the instrument, never a chromatogram, so a
  native archive held only the two run-wide traces summed from its MS1 spectra while LabSolutions'
  own mzML export of the same run carries one TIC/BPC pair per acquisition event (`TIC1` … `BPC25`
  on a 25-event DIA method) — the rule that the source's chromatograms are kept and a summed one
  added only where none exists (0.12.4) was not reachable from this lane. The glue now asks
  `MassChromatogramMng` for each event's traces (`ChromatogramCount` / `ChromatogramMeta` /
  `ChromatogramData`, ABI 5), through the two calls whose values equal the export exactly:
  `GetChromatogrambyEventWithoutSmoothing` — `GetTICChromatogram` and the smoothing variant hand
  back a SMOOTHED trace on a profile-bearing file (12968, 13014, 13054 … for the export's 12877,
  13109, 12673 …) — and `GetBasePeakChromatogram(0, 0, transition)`, whose two integers are a
  retention-time window in ms. Ids follow the export (`TIC<event>`/`BPC<event>`; `TIC<segment>-<event>`
  on a multi-segment run), times arrive in seconds and are stored in minutes with
  `chromatogram-time-to-minutes` declared, as the mzML lane does. Measured on Blind_P1_pos_012 and
  the two DIA_Hela runs.
- **The instrument's serial number and model are read from the `.lcd` itself.** The vendor library
  states neither (`SystemName()` is the operator's name for the whole system, `neo-ms`); the file's
  `GUMM_Information/GUMMSubStg/SystemInformation` stream lists every unit of the system
  configuration, and the MS unit's `<USBSN>` is exactly the `instrument serial number` LabSolutions
  exports (`O12035900220JA` for Blind, `O12035600067JA` for the DIA runs), its `<IN>` the model
  (`LCMS-9030`). Read by `shimadzu_meta` on any host; `instrument model` is now the model, the
  system name a user param beside it. The configuration also states what ProteoWizard's
  Reader_Shimadzu states for the family: two quadrupoles and the TOF, and a microchannel-plate
  detector counting pulses. The `sourceFile` entry carries ProteoWizard's `Shimadzu Biotech LCD
  format` and `Shimadzu Biotech QTOF nativeID format` terms beside the SHA-1.

## [0.12.4] — 2026-09-15

**Output change.** An archive of a source that carries its own TIC or base-peak chromatograms —
most mzML files do — now stores them, and a summed one is added only for the kind the source lacks;
an mzML written from such a source likewise.

### Fixed

- **A source's TIC and base-peak chromatograms are stored; a TIC or a base-peak chromatogram is
  summed over the MS1 spectra only when the source carries none of that kind.** The converter
  synthesized a run-wide TIC/BPC pair and then dropped every source chromatogram of those two types
  as a duplicate, one INFO line each. A LabSolutions mzML export of a Shimadzu LCMS-9030 run carries
  one pair per acquisition event — `TIC1` … `BPC25` on a 25-event DIA method — and the archive held
  none of them, only the run-wide pair, which cannot give them back; a Bruker `.d`'s HyStar MS trace
  went the same way. Every source chromatogram is now written (`finish_chromatograms`), and of the
  synthesized pair only the kind the source lacks, ahead of the source's as before, so an archive of
  a source without them is unchanged. `--to mzml` and the `.mzpeak` → mzML export do the same: the
  source's TIC and base-peak traces are written, and the pair mzdata's writer sums over the written
  mass spectra is added only for the kind missing (before, both source traces were dropped whenever a
  mass spectrum had been written). One log line states what was stored and what was summed.
  `--no-chromatograms` still synthesizes nothing.

## [0.12.3] — 2026-09-13

**Output change.** Archives of an mzML whose chromatograms had no usable index gain them (68 of the
corpus's 141 non-indexed mzML sources; 136 declare a chromatogram list), and SIM and SRM
chromatograms change type accession. An mzML written from an archive that holds wavelength spectra
gains those, and filtering such an archive treats them as the export does.

### Fixed

- **A non-indexed mzML's chromatograms are read.** mzdata reaches an mzML's chromatograms only
  through the `<indexList>` of an `<indexedmzML>`, so a plain `<mzML>` gave none: 614 chromatograms
  over 68 corpus archives, among them the Shimadzu scheduled-MRM run's 143 SRM traces and all 41 of
  the ABI pressure-trace run's. The conversion wrote synthesized TIC/BPC in their place, exit 0 behind
  a warning. The converter now scans the `<chromatogramList>` with the tokenizer mzdata reads it
  with, starting at the list so the spectra before it cost nothing, and gives mzdata the index the
  file lacks. The same check repairs an index that parses but points at the wrong bytes (a silent
  loss in the mzPeak lanes until now) and keeps one that points at the indentation before each
  element, as ThermoRawFileParser and mzdata's own writer record it; it never replaces an index with
  a scan that finds fewer chromatograms. More losses on that path are closed: one chromatogram that
  fails to parse no longer hides every one after it; two chromatograms with one id are both stored; a
  `count="0"` over real chromatograms is not believed; a file cut off inside the list keeps what came
  before the cut; and an element whose `index` attribute is not an integer, which mzdata `expect`s
  under `panic = "abort"`, costs that chromatogram instead of the whole conversion.
- **SIM and SRM chromatograms are stored under their chromatogram terms.** mzdata writes them as
  MS:1000472 and MS:1000473, which PSI-MS defines as two Agilent instruments, and reads those back as
  no type at all, so the archive → mzML export wrote every SRM trace untyped. They are MS:1001472 and
  MS:1001473 now, and an archive written before reads its SIM and SRM traces as such (vendored writer
  and reader patches).
- **A chromatogram-only mzML keeps its own TIC on the mzML lane.** With no spectrum written, the
  writer's TIC and base-peak chromatograms were written empty (`defaultArrayLength="0"`), and the
  source's real ones had been dropped for them. A source TIC or BPC that a synthesized one does
  replace is now named in the log, and the archive's empty placeholder chromatogram is no longer
  exported as one.
- **The `.mzpeak → .mzML` export writes the wavelength (UV/PDA) spectra**, with what their scans
  state (the vendored reader never read the wavelength scans facet). It read the mass-spectrum facets
  only, so a PDA run's archive came out without its UV spectra, silently. They are placed among the
  mass spectra by retention time.
- **Filters treat wavelength spectra alike in both routes.** `--ms-level` leaves them out, with a
  warning: a wavelength spectrum has no MS level, and in a search engine's MS2 slice it reads as MS1
  profile data. `--rt` keeps those inside the window. Filtering into an archive used to copy them
  whole under both, so it and a filtered export disagreed; now filtering into an archive and exporting
  that writes the spectra a filtered export does, and the wavelength facets' footer counts follow.
- **A wavelength spectrum no longer lands in an mzML's TIC**, on the export and on `--to mzml` from
  an mzML source. mzdata's writer sums every spectrum it writes, so a PDA run's absorbance, negative
  values included, sat in the mass spectrometer's TIC and base-peak chromatogram. Nor does such a
  spectrum carry what that writer invents for it (`ms level` 0; `positive scan`, which pyOpenMS read
  back as the polarity; a second copy of its type term; an `ion injection time` of 0): a byte sink
  blanks those in place, as the one for unknown isolation windows does. The export also leaves out
  the total ion current, base peak and lambda max the archive computed from the arrays, and of the
  observed wavelength range keeps only what a source stated. Import still replaces a wavelength
  spectrum's stated TIC and base peak with computed ones, so the archive of ProteoWizard's Waters PDA
  file does not hold them to export.

## [0.12.2] — 2026-09-12

**Packaging only.** The binaries are unchanged; what changes is who signed them.

### Changed

- **The macOS binaries are signed with a Developer ID certificate and notarized by Apple.**
  Until now they were ad-hoc signed, which macOS treats as unsigned: a quarantined copy — and
  Homebrew marks every cask download as quarantined — was killed the moment it ran. The release
  workflow now signs with `Developer ID Application: Oliver Kohlbacher (9WF4NVY9MY)` under the
  hardened runtime and submits each build to `notarytool`, failing the release if Apple refuses.
  Signing is optional by construction: with no certificate secret the binaries stay ad-hoc signed
  and the release still ships, so a fork still builds the whole matrix.
  **A `.tar.gz` cannot carry a stapled ticket** — no archive format can, since stapling writes into
  a bundle or a disk image and there is neither here. The ticket is registered against the binary
  itself, so the first run of a quarantined copy checks with Apple over the network and every run
  after that is offline. Nothing else differs.
  **Why the hardened runtime needed entitlements:** it enforces library validation, and the Thermo
  reader dlopens Microsoft's `libhostfxr`, whose Team ID is not ours — a hardened build with no
  entitlements dies at `dlopen` before reading a byte. Measured one entitlement at a time on
  macOS 26.5 / arm64: `disable-library-validation` alone gets past `dlopen` and then fails in
  `coreclr_initialize`; adding `allow-jit` works. `.github/mzpeak-convert.entitlements` keeps a
  third, `allow-unsigned-executable-memory`, for the cross-compiled x86_64 slice, whose JIT path
  this runner cannot exercise. Every other lane runs hardened with no entitlements at all.

## [0.12.1] — 2026-09-12

**Output change, timsTOF only.** Every Bruker TDF archive changes; no other lane does.

### Changed

- **The chunked layout and zstd 22 are the timsTOF ims-compact defaults** (`--no-ims-chunked`
  returns the flat one). The flat "archive" layout stored ABSOLUTE integer TOF, which cost 64.7 % of
  the peaks facet on PXD059079's 2485.d — 2.19 B/peak. The chunked layout stores TOF relative to each
  50-Th chunk's start, a quarter of that (23.2 %), and pays for it in the mobility column, which
  loses its run-length ordering (7.3 % → 44.9 %). The trade is favourable: measured on that file,
  126.35 MiB → 116.45 MiB at zstd 5, and **114.79 MiB at zstd 22 (−9.1 %)**, taking raw/mzpeak from
  1.085× to 1.194×. The m/z axis becomes page-prunable at the same time, so XIC and m/z-slice queries
  are ~20× faster — previously that speed cost size, and now it does not.
  Level 22 rather than 5 because these archives are written once and distributed: it is 1.4 % smaller
  than 5 and costs ~6× the encode time (5.2 s vs 0.83 s on 2485.d). `--zstd-level` overrides it.
  The encodings were re-measured on the real columns before changing anything and are unchanged:
  BYTE_STREAM_SPLIT beats DELTA_BINARY_PACKED by 8.7 % on `tof` and 24.8 % on `intensity`, because
  the TOF axis is sparse — 8.4 peaks per mobility scan, median consecutive delta 2,668 of 636,030.
  **The deviation this makes default:** the archive now holds a CHUNK `spectra_peaks` facet beside a
  POINT `spectra_data` facet, which conformance.md item 4 records as a deliberate mixed-layout-family
  deviation from the spec. A reader that assumes one layout family per entity must be able to read
  both facets of a timsTOF archive; the vendored reader, mzPeakViewer and speXtract already do.

## [0.12.0] — 2026-09-11

**Output change.** An indexed mzML that declares a non-UTF-8 encoding now keeps its source
chromatograms in both lanes (below). No corpus archive is affected: the one corpus mzML that is
both indexed and non-UTF-8, `general-ms/thermo-ltq-orbitrap-velos/`
`TMT_Erwinia_1uLSike_Top10HCD_isol2_45stepped_60min_01-20141210.mzML` (ISO-8859-1), declares only
a `TIC`, which synthesis replaces anyway, and its archive
`TMT_Erwinia_1uLSike_Top10HCD_isol2_45stepped_60min_01.mzpeak` is converted from the `.raw`. The
other non-UTF-8 XML sources are a non-indexed mzML without a `<chromatogramList>`
(`bruker-microtof-q2`) and imzML.

**Output change.** The m/z columns of point-layout facets are encoded differently, with the values
unchanged (below). Every native SciEX grid archive changes and gets smaller, as does every archive
with an m/z-lattice or grid f64 fallback column, or written with `--layout point`. Chunked facets
keep their bytes.

**Output change.** Rebuilt archives also change in these ways, each described in its entry below: a
data facet's footer count is an index bound and the secondary facets carry none; `transformations`
lists what a conversion applied; chromatogram times are minutes on every lane; native Bruker
archives carry HyStar device traces, and ims-compact archives a `conversion_route`; BAF archives
record their members and run; mzML-lane archives hold ProteoWizard's run and software ids decoded;
and a vendor directory embeds its side-files under one rule, without its raw signal files.

### Added

- **Release archives for Linux and Windows.** Beside the two macOS archives, every release now
  publishes Linux x86_64 and aarch64 (`.tar.gz`, built in `manylinux_2_28` so they start on glibc
  2.28 and newer — RHEL/Rocky/Alma 8 and 9, which a build against Ubuntu 22.04's glibc 2.35 would
  not) and Windows x86_64 and ARM64 (`.zip`, with the .NET glue for the native SciEX, Shimadzu and
  Agilent readers under `glue\`). Each archive is built natively on its own architecture and
  verified there — the PE machine field or the glibc floor, a smoke conversion, the Agilent host
  booting, Shimadzu's BinaryFormatter switch — and published with a `.sha256` sidecar. One job now
  attaches everything after re-checking every sidecar, so the platform jobs no longer race to create
  the release, and a platform that fails no longer holds back the others. A pull request that edits
  the workflow runs the whole matrix as a dry run; `workflow_dispatch` takes `only` to backfill a
  platform onto an existing tag without rebuilding the archives already published. The vendor
  readers are unverified on Windows ARM64: the vendor DLLs are x64, so use the x64 archive there.
- **The converter finds its .NET glue beside the executable.** With `MZPC_SCIEX_GLUE`,
  `MZPC_SHIMADZU_GLUE` or `MZPC_AGILENT_GLUE` unset it looks in
  `glue\<name>\` next to `mzpeak-convert.exe` — the Windows release archive's layout — so an
  unpacked release needs none of them; a variable that is set still wins. Pinned host-independently
  by `pwiz_layout::tests::glue_dir_prefers_the_variable_then_the_release_layout`.
- **The corpus harness builds one archive per sample of a multi-sample WIFF.** Both lanes now refuse
  a multi-sample `.wiff` without `--sample` (see Fixed). At the next rebuild, `En_PPY.wiff`
  (117 samples) and `IPX0002633001_D-239.wiff` would go from a silent one-sample archive to a
  failed box job. A descriptor may now list the samples it publishes:
  `convert: {input: En_PPY.wiff, samples: [1, 2]}`. `tools/corpus_reconvert.py` then builds each
  sample as `<stem>.sample<N>.mzpeak` with `--sample N`, on the host or as one box job per sample.
  A unit's former single archive is reported as `SUPERSEDED ON DISK`, and the run exits 1 until
  it is removed. `box_convert_remote.ps1` keeps `--sample N` on its msconvert fallback, a
  hand-written box manifest line can carry it, and `tools/lane_pairs.ps1` takes `'En_PPY.wiff@2'`.
  Which samples to publish is the owner's decision, so no corpus descriptor lists any yet.
- **Every release archive ships `THIRD-PARTY-NOTICES.md`, and every release its own SBOM.** The
  archives carried only the binary, `LICENSE` and `README.md`, although the binary links about 400
  crates whose licenses ask for their notices to travel with it. The notices file now goes into all
  six archives, and each release job checks it is there. A new `sbom` job runs `cargo metadata
  --locked` through `tools/gen_sbom.py`, refuses an SBOM whose component version is not the tag's,
  and attaches `mzpeak-convert-<version>.cdx.json` with a `.sha256` sidecar. `gen_sbom.py` now
  records a git source such as the mzdata fork, which the purl alone passes off as the crates.io
  release of the same version. The tracked `sbom.cdx.json` is gone: it still described
  mzpeak-convert 0.1.0 with 395 components (mzdata 0.64.1, arrow 57.0.0), nothing regenerated it,
  and README and the manual linked it as the inventory. Publishing now needs at least one platform
  archive, so a run whose platforms all failed cannot publish a release holding only the SBOM. A
  failed SBOM job is treated like a failed platform: the archives that built are attached without
  it, and the run goes red. The job runs on every dispatch, whatever `only` names. `gen_sbom.py`
  writes no timestamp or serial number, so regenerating from the tag's `Cargo.lock` re-attaches
  the same file.
- **`metadata.conversion_route` names the timsTOF route that built an archive** (review D13/M35).
  The default lane falls back to the mzdata reader when timsrust cannot decompress a frame (newer
  timsTOF, e.g. 5.1.x), with the same recorded command line, so a fallback archive was recognisable
  only by what it lacks. Both ims-compact lanes now write
  `{"route": "ims-compact", "reader": "timsrust" | "timsdata"}` and the fallback writes
  `{"route": "mzdata-fallback", "reader": "mzdata", "reason": <the error>}`.
  `ims_compact_fallback_arm_records_the_route_it_took` forces the fallback arm with injected errors,
  and `convert_file_writes_the_route_it_is_handed` pins the block in the archive.
- **Native Bruker archives carry the LC system's device traces.** A timsTOF `.d` records its
  pumps, column oven and autosampler in HyStar's `chromatography-data.sqlite`, which only the mzML
  lane (through ProteoWizard) used to read; the native TDF and TSF lanes wrote the synthesized TIC
  and BPC alone. Every Bruker lane now opens that file read-only and writes each trace after the
  TIC/BPC (`--to mzml` from a `.d` after the spectra, in HyStar's seconds: the TSF run's mzML now has
  the 8 chromatograms its archive's export has, not 2), with ProteoWizard's `chromatogram title` and
  `Instrument` parameters: a pressure,
  flow-rate or temperature trace as that PSI-MS chromatogram type with a pressure, flow-rate or
  temperature array, anything else (solvent composition, setpoints, valve angles) as ProteoWizard's
  generic `chromatogram` (MS:1000625) with a non-standard array named after the trace, each in the
  unit HyStar states. The type is a parameter as well as the typed column, so an mzML export of the
  archive states it. The value arrays are stored as auxiliary arrays, which keep their own unit, and
  times are minutes like every other chromatogram: HyStar records seconds, so the archive declares
  `chromatogram-time-to-minutes` (below). HyStar's own MS traces give way to the
  synthesized TIC/BPC, as a source TIC/BPC always has; that includes its MS/MS TIC
  (`TIC,±AllMS/MS`, on every corpus run), which the spectra still yield. A user-defined trace whose
  unit is a pressure or a flow rate is typed as one (ProteoWizard does that only for a temperature).
  mzdata has no unit for bar, so a trace in bar is stated in pascal, as 64-bit floats that divide
  back to the stored value exactly, and the archive declares `bruker:trace-unit-rescale` in
  `transformations`. HyStar stored the four Thermo pump and column-oven traces of PXD079300's
  `…_27806.d` in overlapping chunks, every sample three times and out of time order (1,079,478
  points for 359,826 samples on each pressure trace): such a trace is written in time order with
  each exact (time, value) repeat once, and the archive declares `bruker:trace-sort-dedup`. A
  database in WAL mode is skipped with a warning, since SQLite cannot open one without creating
  files beside it; no corpus file is in WAL mode. The 32 corpus runs with the file hold 698 such
  traces, 139 of them in bar (5 on each of the 27 PXD059079 runs, 2 each on PXD076703 and
  PXD078573); their published archives change only when reconverted. On the TSF run behind
  ProteoWizard's `timsTOF_autoMSMS_Urine_50s_neg` test file the six Elute traces match its mzML in
  values, times, unit and chromatogram type (the two solvent traces through the `chromatogram`
  parameter; their typed column stays null). Pinned by `bruker_traces::tests` (an in-memory HyStar
  database) and `tests::finish_chromatograms_writes_the_bruker_device_traces`, which also checks
  that the input directory is left untouched.

### Fixed

- **Thermo isolation windows that the reader library computed are written target-only.**
  thermorawfilereader (0.8.0, the copy mzdata wraps, and 0.7.2 alike, their .NET bundles
  dotnetrawfilereader-sys 0.8.0 and 0.7.3) takes a precursor's isolation
  width from the scan's `MS<n> Isolation Width` trailer. For a scan without that trailer it takes the
  scan filter's width and halves it, and the window constructor halves it again; a negative filter
  width inverts the window. mzdata copies those bounds as stated. The published archives therefore
  carry 13,004 MS3 windows at −0.25/−0.25, with the lower bound above the upper
  (`ec04479_qy_4cell_SanJose_A1`), and 26,487 MS2 and SRM windows a quarter or half of the method's
  width: `2013_30_Amrutha_050713_1` ±0.25 where its method says 2.00 and ProteoWizard ±1.0,
  `SZB8102938` ±0.25 for a method width of 2.00, and `LD401_001fmol_r1` ±0.175 for a Q1 width of
  0.7. A Thermo window now keeps the library's numbers only when its scan's own trailer states a
  positive width and the window is neither empty nor inverted. Any other window keeps its target
  and gets null offsets, declared as `thermo:target-only-isolation-window` in `transformations`
  and warned about once per run with the count. `--to mzml` applies the same rule and writes the target only.
  Windows with a stated width are unchanged (`small.RAW` ±1.0, as ProteoWizard; ec04479's MS2 ±0.25
  for its 0.50 trailer). The four archives above need rebuilding. Pinned by the tests in
  `src/thermo_isolation.rs` and `contract_strings::transformations_block_pinned`.
- **`--to mzml` wrote an isolation window of unknown width as a window from 0 to twice its
  target.** Every lane holds a window without a stated width as its target with both bounds 0 (a
  Waters DDA set mass, a TSF trigger mass without a width, mzdata's mzML reader on a target-only
  window), and the mzPeak writer stores null offsets for it. mzdata 0.66's mzML writer always writes
  `target − lower bound` and `upper bound − target`, so the export said lower offset +target and
  upper offset −target: `tests/fixtures/target_only_window.mzML` came out as 445.3 / −445.3. The
  export sink now blanks exactly that pair with spaces of the same length, which leaves the window
  target-only, as ProteoWizard writes a window it knows no width for, and keeps every `<indexList>`
  offset true. The `<fileChecksum>` is left alone: mzdata computes it before flushing its own
  buffer, so it did not match the file before either. Pinned by
  `run_metadata_native::a_target_only_isolation_window_exports_to_mzml_target_only` and the
  split-write tests in `src/mzml_isolation.rs`.
- **`--rt` paired a chromatogram's auxiliary values with the wrong times.** A chromatogram array
  with no column in `chromatograms_data` (a native Bruker archive's device-trace pressure or solvent
  percentage, above) is stored in `chromatograms_metadata.auxiliary_arrays`, one value per point.
  The filter cut each chromatogram's time rows and `number_of_data_points` to the window but kept
  those arrays whole, so a reader paired the kept times with the first values and an mzML export
  wrote value arrays longer than `defaultArrayLength` (58 times beside 352 pressures on a TSF run
  filtered to 1–2 min). They are now cut with the same per-point mask as the times; one that cannot
  be cut value by value (an encoded buffer, a variable-width type, or not one value per point) stops
  the filter. A chromatogram facet with no time axis to cut on keeps its metadata unchanged, as it
  keeps its data, where its point counts used to be set to 0. Pinned by
  `tests::an_rt_window_cuts_the_device_trace_values_with_their_times`.
- **`x.mzpeak -o y.mzML --rt a-b` cuts the chromatograms to the window.** The direct export kept
  the spectra in the window but wrote every stored chromatogram whole, while rewriting the archive
  with `--rt` first and exporting that cut them: on the private TSF run's archive with `--rt 0-0.03`,
  15 spectra beside all six HyStar traces uncut (352 points of pressure) one way, none of their points
  the other; with `--rt 0-0.05`, `tiny.pwiz.1.1`'s `sic` kept all 10 points where the rewrite keeps 4
  (0.11.5's direct export wrote 10 as well). The export now
  cuts each chromatogram as the rewrite does, in the unit its time array states, every array to the
  same points. Pinned by `tests::a_filtered_mzml_export_cuts_the_chromatograms_to_the_window`, which
  compares both routes.
- **An mzML output's `<chromatogramList count>` said 2 whatever followed.** mzdata's writer starts
  the count at its own TIC/BPC pair and writes it with the first chromatogram, and no lane set it,
  so every source chromatogram passed through (`.mzpeak` → mzML, mzML → mzML) left it short: 2
  around 8 chromatograms on a TSF run's archive. It is now the chromatograms written plus that pair.
  Pinned by `tests::the_mzml_export_counts_and_types_the_device_traces`.
- **The mzML export of an archive with device traces could not be converted again.** mzdata's
  mzML reader has no case for the `flow rate array` (MS:1000820), `pressure array` (MS:1000821)
  and `temperature array` (MS:1000822) such an export writes, so each came back untyped, and both
  `x.mzML -o y.mzpeak` and `x.mzML -o y.mzML` aborted in mzdata's array naming (exit 134, nothing
  written) on the export of every archive holding HyStar traces, as on any mzML with such an
  array. An array whose type mzdata knows the accession of now takes that type and the
  parameter's unit; any other unreadable array is kept, with a warning, as a non-standard data
  array named after its parameter. The mzPeak lane samples the chromatogram schema from time and
  intensity alone, so every other chromatogram array, a non-standard one included, is stored as an
  auxiliary array in its own unit and data type under its own name, as the native lane stores the
  same traces. Converted back from their exports, a PXD059079 run's archive (25 traces) and a TSF
  run's (6) match the exported archives in every trace's (time, value) pairs, and in every pressure,
  flow-rate and temperature trace's chromatogram type, array, unit and data type. Until then the
  first ten chromatograms' non-standard arrays became columns (a Bruker export's first one:
  `Fraction A - [%]` on the TSF run), which read back without their name, went out again as a
  `non-standard data array` with no value, and came back as a column named ''; any mzML with a
  non-standard chromatogram array among its first ten chromatograms is now stored the new way.
  Pinned by `tests::an_mzml_export_of_device_traces_converts_back`, which converts an export twice,
  and `tests::unreadable_chromatogram_arrays_get_names_the_writers_accept`.
- **mzML → mzML dropped every chromatogram's type.** mzdata's mzML reader moves the type cvParam
  into the typed field and its writer writes the parameters alone, so the output stated no
  chromatogram type, which mzML requires (tiny.pwiz's selected ion current trace among them, and
  the device traces above). The term is now written back unless a parameter still states a type,
  from a table checked against `psi-ms.obo`; mzdata's own maps the selected ion monitoring and
  selected reaction monitoring types onto two instrument-model accessions. The `.mzpeak` → mzML
  export of an archive converted from mzML states the type again too. Pinned by
  `tests::mzml_to_mzml_keeps_the_chromatogram_type` and
  `tests::chromatogram_type_params_are_the_psi_ms_terms`.
- **An indexed mzML declaring a non-UTF-8 encoding lost all its chromatograms, with exit code 0.**
  mzdata's reader is UTF-8 only, so an ISO-8859-1 / latin1 / windows-1252 input is transcoded into
  a UTF-8 temp copy first, and that rewrite changes byte lengths: `encoding="ISO-8859-1"` becomes
  the five-bytes-shorter `encoding="UTF-8"`, and every high byte becomes two. Every `<offset>` in
  the copy's `<indexList>`, and its `<indexListOffset>`, then pointed at the wrong byte. mzdata
  failed to read the index (said only at debug level: `close tag </indexList> does not match any
  open tag`), fell back to a scan that finds the spectra, and could no longer enumerate the
  chromatograms, which it reaches only through that index. On `tests/fixtures/tiny.pwiz.1.1.mzML`
  the mzPeak lane logged `2 synthesized + 0 from source`, and `-o x.mzML` wrote only the writer's
  own TIC/BPC: the `sic` trace was gone from both. The transcoder now rebuilds the copy's index,
  each offset from the new position of the `<spectrum`/`<chromatogram` tag carrying its id and
  `<indexListOffset>` from `<indexList`, and drops its `<fileChecksum>`, which hashes the original
  bytes and which mzdata never checks. imzML goes through the same transcoder but has no XML offset
  index (its offsets point into the `.ibd`): a Latin-1 imzML and a same-length UTF-8-declared copy
  convert identically. The `convert_to_mzml` comment that blamed spectrum iteration for lost
  chromatograms was describing this failure and is corrected. Pinned by
  `tests/latin1_indexed_mzml_chromatograms.rs`, including a variant with high bytes.
- **Reading fewer chromatograms than the source declares is now a warning**, in both lanes and
  whatever the cause: `<chromatogramList count>` is checked against what the reader yields. The
  only warning before fired for a non-indexed mzML, so a stale index lost traces in silence.
- **An indexed mzML with an empty `<referenceableParamGroup id="…"/>` lost all its chromatograms,
  with exit code 0.** mzdata panics on such a group once it is referenced (ProteomeDiscoverer
  emits them), so the converter reads a sanitized copy in which each is written as an open/close
  pair. Only the header before `<spectrumList` changes, but it grows, so every `<offset>` in the
  copy's `<indexList>`, and its `<indexListOffset>`, pointed short of its element. mzdata failed to
  read the index (said only at debug level: `close tag </run> does not match any open tag`), fell
  back to a scan that finds the spectra, and could no longer enumerate the chromatograms, which it
  reaches only through that index: `tests/fixtures/tiny.pwiz.1.1.mzML` declared UTF-8 with one
  empty group logged `2 synthesized + 0 from source`, and the `sic` trace was gone from both lanes.
  The rewrite is header-only, so every indexed element moves by the same number of bytes: the
  copy's offsets are now shifted by that delta, the body is still streamed, and only the index tail
  is read into memory. The copy drops its `<fileChecksum>`, which hashes the original bytes and
  which mzdata never checks. A source whose `<indexListOffset>` does not point at its `<indexList>`
  is copied as before. No corpus archive is affected: no corpus mzML carries an empty group. Pinned
  by `tests/empty_param_group_indexed_mzml_chromatograms.rs`.
- **`--ims-chunked` on timsTOF now writes ONE layout family for the spectrum entity.** The path
  chunked only the peak facet and left the — empty, centroid-only — data facet at the point default,
  so every chunked timsTOF archive was point `spectra_data` beside chunk `spectra_peaks`: on 0.9.2
  the writer's one-family-per-entity check aborted the conversion outright ("layout family mismatch
  between spectrum facets", ~2 s in, on two diaPASEF runs); since 0.9.3 relaxed that check to a
  warning it wrote the mixed archive and warned. The data facet is now declared chunked too, with
  the same chunk-shaped fields as the peak facet, so an empty `spectra_data` still carries a
  well-formed chunk schema and the entity keeps one layout family (the scope proposed in
  HUPO-PSI/mzPeak-specification#21) without leaning on the relaxation, which is untouched:
  dual-representation archives still pick per facet. Only the empty `spectra_data` member changes.
  Verified on PXD059079 `…_2499.d` and a private diaPASEF run: both `spectrum_array_index` footers
  say `chunk`, and `validate_everything.py` passes at max sensitivity (0 errors, 0 warnings). The
  default (point) layout is unchanged.
  Regression test: `ims_chunked_spectrum_facets_share_one_family` (corpus-gated, `--ignored`).
- **Opening a Bruker TSF `.d` no longer writes into it.** `TsfReader::open` used rusqlite's default
  open, which is read-write and CREATES a missing file, so opening a `.d` that has no `analysis.tsf`
  left an empty one inside the user's raw data. A normal conversion reaches the TSF reader only for
  a `.d` with a non-empty `analysis.tsf` and no non-empty `analysis.tdf`, so it never did this; a
  direct open did, and the corpus still holds one such stub — created 2026-08-10, beside a TDF run's
  real 192 MB `analysis.tdf` — that had passed for a TSF fixture. Opened read-only now, like the
  converter's other SQLite opens (timsrust, which the TDF lanes use, still opens an existing
  `analysis.tdf` read-write, after an existence check). A read-only open of a file with a hot
  journal now reports SQLite's own error rather than "GlobalMetadata missing/invalid". Pinned by
  `bruker_tsf::msms_tests::open_never_writes_into_the_input_directory`.
- **`--to mzml` on a SciEX `.wiff` refuses what the mzPeak lane refuses, and honours
  `--sample`.** The 0.11.3 refusals (MRM/SIM dwell runs, unreadable samples, a multi-sample
  file without `--sample`) and the sample selection ran on the native mzPeak lane only; the
  mzML export opened the reader and streamed every spectrum. On Windows,
  `En_PPY.wiff -o x.mzML` wrote every dwell of all 117 samples as one-point spectra of a
  single run and exited 0, and `--sample N` was ignored. Both lanes now open the file
  through `SciexReader::open_run`, and the decision moved out of the Windows-only reader
  into `src/sciex_run.rs`, whose tests run on every host. The refusal messages are
  unchanged; a `--sample` above `i32::MAX` is now refused as out of range instead of
  wrapping past the bound.
- **`--via-msconvert --to mzml` no longer passes a previous run's mzML off as this run's.**
  msconvert was handed the final output path as `--outdir`/`--outfile`, and success meant
  `output.exists()`. Under `--force` a file left by an earlier run satisfied that check, so
  the command exited 0, logged "wrote …" and left the old mzML in place. Real ProteoWizard
  gets there with `--force` over an existing `-o x.mzML.gz` (or `.mzml` on Linux), for which it
  writes a different file name. msconvert now writes into a fresh directory beside the output
  (not the temp dir, so the rename cannot cross a volume), created exclusively under a hidden
  `.mzpc-msconvert-<pid>-<clock>-<n>` name and never reused, so neither a same-pid run on shared
  storage nor a crashed run's leftovers can supply its mzML; only the file it
  wrote there is renamed into place through `TmpGuard` like every other mzML export, and a
  `.mzML.gz` output is gzip-compressed from that file rather than left to msconvert's
  naming. The directory is removed on every error return, taking a crashed msconvert's stray
  `.partial` with it, and on a panic by the panic hook, which sweeps it with the in-flight
  `.tmp` files: the release build aborts without running destructors, and the directory sits
  beside the output holding msconvert's whole mzML. The same guard stops the `--via-msconvert`
  mzPeak lane leaking `mzpc-msconvert-<pid>` in the temp dir when msconvert is not found, which
  returned before any cleanup; `tmp_cleanup::msconvert_not_found_leaves_no_working_directory`
  pins both lanes with `TMPDIR` pointed at a scratch directory, and
  `msconvert_dir_is_swept_by_the_panic_hook` the sweep. `tests/mzml_export_atomic.rs` drives the
  lane with stand-in scripts: against the unfixed build, one that exits 0 without writing produced
  exit 0 and "wrote …/out.mzML" over the untouched previous file; it must now fail with that file
  byte-identical and nothing beside it. One that writes its mzML must land under the requested
  name, gzipped for `.mzML.gz`, and reparse.
- **`--via-msconvert` refuses a multi-sample WIFF without `--sample` instead of keeping its
  last sample.** With one `--outfile`, msconvert writes every run of a multi-run source onto
  that path in turn and the last one wins (En_PPY: 117 samples, one survived), under exit 0
  and without a warning. Only the native SciEX lane refused such a file, and it runs on
  Windows alone, while the msconvert lanes also run under Wine with a user-supplied msconvert.
  msconvert prints `writing output file:` once per run before writing it (`processFile` in
  pwiz's `msconvert.cpp`), so both msconvert lanes, mzPeak and `--to mzml`, now count those
  lines in the log they already capture and refuse more than one, giving the count for
  `--sample <1..N>`; the `--to mzml` lane removes the file msconvert left at the output path,
  and now passes `--sample` on as `--runIndexSet` as well, without which the refusal would
  have had no way out. Dropping `--outfile` and counting the mzML files instead is not
  enough: pwiz names each run `<wiff>-<sample name>`, so samples that share a name overwrite
  each other there too. The refusal comes after msconvert has converted every run, as the
  truncated conversion did. `--sample 0` is refused for every lane; the msconvert lanes used
  to turn it into run index 0, sample 1. `tests/msconvert_multi_run.rs` pins both directions
  with a stand-in msconvert that writes two runs, or one when `--runIndexSet` picks it.
- **The msconvert lanes also refuse a sample msconvert could not open.** ProteoWizard's WIFF reader
  catches a sample that throws on open, prints `[Reader_ABI::read] Error opening run <i> in <file>`
  and goes on with the rest, and msconvert exits 0. The refusal above counted only the runs written,
  so a two-sample WIFF with one unreadable sample came out as one run, exit 0; and because
  `--runIndexSet` counts the runs pwiz could open, `--sample 2` of three with sample 1 unreadable
  converted sample 3. Both lanes now refuse when the captured log holds that line, and quote it.
  Pinned in `tests/msconvert_multi_run.rs` with a stand-in that reports one unreadable sample.
- **The `.mzpeak` filter lane no longer refuses archives with wavelength spectra.** Every
  Parquet member is classified, and the UV/PDA scans facet (`entity_type=wavelength_spectrum`,
  keyed by `source_index`) fell into the "index does not identify its entity" refusal. `--rt`,
  `--ms-level`, `--drop-aux`, `--no-vendor`, `--sdrf` and `--image` therefore all exited 1 on any
  archive holding a `wavelength_spectrum` facet — Waters and Agilent PDA/UV runs included — even
  with no spectrum filter given. Wavelength facets reference only each other and are now copied
  whole; `--rt` says once that it does not truncate them.
- **`--drop-aux` refuses to remove a core facet.** Drop globs matched every member, so
  `--drop-aux '*.parquet'` wrote an archive holding nothing but its index, and dropping
  `spectra_peaks.parquet` or `spectra_metadata_precursors.parquet` wrote an unreadable one — each
  with exit 0. A glob that matches a `spectrum` or `chromatogram` facet whose `data_kind` is not
  `proprietary` now exits 1 before anything is written. That includes a kind this build does not
  know, which the filter treats as a secondary, and `chromatograms_data`, whose removal under `--rt`
  left metadata point counts refreshed from the facet that was dropped. `--no-vendor` still drops
  the Thermo `vendor_*` facets, which are declared proprietary, and
  `--drop-aux 'wavelength_spectra*'` still strips a UV/PDA trace: those facets reference only each
  other.
- **`--ms-level` and `--rt` fail on a missing column or one they cannot read losslessly.** An
  `ms_level` that was absent or not UInt8 read as level 0, and a `time` that was absent or not
  Float64 as NaN, so a writer type change would have made either filter keep 0 spectra and exit 0.
  Another integer width for `ms_level`, or float width for `time`, is now cast; an absent column,
  another kind of type, or an `ms_level` that does not fit UInt8 exits 1.
- **`--rt` refreshes chromatogram point counts in current archives.** The refresh knew only the
  pre-0.7 nested `chromatogram` struct, so the flat `chromatograms_metadata.parquet` the converter
  writes today was copied verbatim: on `tiny.pwiz.1.1` converted by 0.11.5, `--rt 0-0.0001` left
  2 points in `chromatograms_data` while the metadata still declared `[3, 3]` and a footer total
  of 6. Both now follow the truncation, and the refreshed `number_of_data_points` keeps the
  column's own integer type. Without `--rt` the facet is copied verbatim rather than re-encoded.
- **A data facet's `<entity>_count` is an index bound again.** Since 0.11.2, `spectrum_count` on
  `spectra_data` and `spectra_peaks` (and `chromatogram_count` / `wavelength_spectrum_count` on
  `chromatograms_data` / `wavelength_spectra_data`) was the number of entities with rows in that
  file — a cardinality. A data facet's indices are sparse, so readers that bound iteration by the
  count lost spectra without an error: `090701-LTQVelos-unittest-01` declares 43 on a
  `spectra_data` whose largest index is 84, and `Hela_QC_PASEF_Slot1-first-6-frames-ms2-centroid`
  309 on a `spectra_peaks` that reaches index 1,748 — a centroid-only run 0.11.1 still bounded
  correctly. The count is now one past the largest index with a row in that file, and 0 when the
  file has none; `<entity>_data_point_count` stays the points in the file, and the primary
  metadata facets keep the run total. The archive rewrite (`--rt`, `--ms-level`, `--drop-aux`)
  stamps the same. Pinned by `tests/footer_counts.rs` and
  `rewritten_data_facets_declare_an_index_bound`. This changes the footers of every archive; the
  corpus is rebuilt at the next release.
- **The metadata secondaries no longer carry an entity count.** The writer stamped the run total on
  `spectra_metadata_scans`, `_precursors`, `_selected_ions`, `wavelength_spectra_metadata_scans`
  and the chromatogram precursors / selected ions, so an MS1-only run's empty precursors facet
  declared every spectrum, issue #1's shape; an `--rt` / `--ms-level` rewrite stamped a third
  meaning there (the distinct `source_index` values left). Neither counts anything a reader can
  plan from, so both omit the key now, and a rewrite also drops it from an older archive's
  spectrum and chromatogram secondaries. Pinned by `secondary_facets_carry_no_entity_count` and
  `filter::tests::rewrite_leaves_no_entity_count_on_secondaries`.
- **A rewritten facet no longer embeds the pre-filter counts in `ARROW:schema`.** arrow-rs folds a
  Parquet file's key-value footer into the schema it reads, and the `.mzpeak` rewrite (`--rt`,
  `--ms-level`, `--drop-aux`) handed that schema to its writer, which serialises it into the file's
  `ARROW:schema`. The key-value footer was recomputed, but Arrow C++ and pyarrow return the embedded
  copy as the schema metadata: after `--ms-level 1` on `tiny.pwiz.1.1` converted by 0.11.5,
  `spectra_data` said `spectrum_count=1`, `spectrum_data_point_count=10` on 0 rows, and
  `spectra_metadata` 4 on 3. The writer now gets the schema without its schema-level metadata. That
  loses nothing: an unfiltered archive embeds none, and every key the rewrite embedded was also in
  the key-value footer. Pinned by `rewrite_embeds_no_stale_counts_in_the_arrow_schema`.
- **An archive rewritten with `--ms-level` or `--rt` can be read back.** The rewrite keeps each
  surviving spectrum's original index, but the vendored reader sized its per-spectrum tables (m/z
  models, point, peak and auxiliary-array counts) by the number of rows, so
  `mzpeak-convert f.mzpeak -o f.mzML` aborted with an index-out-of-bounds panic whenever the
  survivors were not `0..n`: on `tiny.pwiz.1.1`, `--ms-level 1`, `--ms-level 2`, `--rt 0-1` and
  `--rt 0-0.0001` all did. The tables now grow to the largest index, and the export walks the
  indices the archive holds rather than `0..n`, which asked for filtered-out spectra and never
  reached the last ones. Pinned by `filtered_archives_read_back` in `tests/filter_lane.rs`.
- **A release is built only from a commit that passed CI.** `release.yml` runs no tests, and
  `windows.yml` cancelled a push's run as soon as the next commit reached `main` — so v0.10.0
  (85afceb), v0.10.1 (5692603) and v0.11.3 (4ff30a6) were released with their `windows` job
  cancelled, never having finished a Windows build and test. A first job now reads the commit's
  check runs and waits, up to 90 minutes, until `build-test (ubuntu-latest)`,
  `build-test (macos-latest)` and `windows` have concluded; anything but `success`, cancellation
  included, stops the release before a platform job starts and names the check. The newest run of a
  job counts, so re-running a cancelled one clears the way — which a backfill of those three tags
  now needs first. A `workflow_dispatch` checks the commit its tag points at, a pull request's dry
  run the pull request's head. Pushes to `main` no longer cancel each other's Windows run, and each
  gets its own concurrency group: with cancellation off GitHub still replaces a run *pending* in a
  group, so the middle one of three quick pushes would never run. Pull requests still cancel a
  superseded run.
- **The release gate stops waiting where waiting cannot help, and names the remedy.** A commit CI
  never ran on — pushed together with a later commit, as v0.7.3 and v0.4.12 were, or a `[skip ci]`
  one — never gets the `build-test` and `windows` check runs, yet the gate waited the full 90 minutes
  for it and then blamed a commit that "reached neither" main nor a pull request. When a commit older
  than three hours still has none of those three ten minutes in, the gate now refuses at once; the
  Release workflow's own jobs, the gate included, are check runs on the same commit and do not
  count. It also resolves the commit through the commits API first, which peels an annotated tag,
  and three HTTP 4xx answers in a row end the gate: every API error used to be retried until the
  deadline, and the check-runs endpoint answers a tag object's own SHA with 422. A 5xx is still
  retried. Every refusal and the timeout now name what to run: `gh workflow run ci.yml --ref <tag>`
  and `gh workflow run windows.yml --ref <tag>`, then a re-run. Replayed against a stand-in `gh`
  that lists the gate's own running check on a push or a pull request: a six-hour-old commit
  without CI check runs ends after 10 simulated minutes on a push, a pull request and a dispatch
  (90 before), an unknown SHA after 2 (90 before); a pass, a pending check, a cancelled job and two
  502s behave as before.
- **`THIRD-PARTY-NOTICES.md` states the licenses and sources the build uses.** It listed `mzdata`,
  `mzpeaks` and `thermorawfilereader` as MIT, where their manifests say Apache-2.0, and `zip` as
  MIT/Apache-2.0 (it is MIT). It also put `mzdata` under a crates.io heading, although the build pins
  it from the `okohlbacher/mzdata@1d53971` git fork (0.66.6 plus mobiusklein/mzdata#58, merged
  upstream and not yet released). The file now carries the Apache License 2.0 text and the NOTICE
  that `arrow` and `parquet` ship, which section 4(d) of that license requires redistributions to
  pass on. It names the .NET assemblies `thermorawfilereader` embeds in the binary, which no
  crate declares: Thermo Fisher Scientific's RawFileReader, under Thermo's proprietary license, and
  OpenMcdf 2.3, under MPL-2.0. Its
  vendor-SDK paragraph no longer names the `bruker_sdk` / `agilent` / `sciex` build features, which
  no longer exist. The license distribution comes from `cargo metadata` at this tree (415
  dependency packages) instead of the 0.1.0 SBOM; `mzpeak_prototyping` stays "not declared
  upstream".
- **A release archive is checked for what it claims before it is attached.** The macOS job printed
  `lipo -archs` without asserting it, and the x86_64 binary never runs on the arm64 runner, so
  nothing stopped an arm64 build shipping under the x86_64 name: both architectures are now
  asserted. Wherever the binary runs, `--version` must print `mzpeak-convert <version>` for the
  version the tag carries, and the smoke archive is read back — its inspection report must count the
  source's spectra and its mzML export must hold them all — where a non-empty file used to pass.
  Replayed on the macOS and Linux steps: a truncated smoke archive, a wrong `--version` and an arm64
  binary checked as x86_64 each fail the job now, and each passed before. The Windows step's
  PowerShell is exercised only by the release dry run.
- **Reading an archive back keeps each spectrum's precursors in their source order.** The vendored
  reader attached a spectrum's (and a chromatogram's) precursors in reversed row order, so
  mzML → mzPeak → mzML turned `[(445.3, 445.34), (645.3, 645.34)]` (isolation target, selected ion)
  into `[(645.3, 645.34), (445.3, 445.34)]`, and mzdata's `precursor()`, the first, named a
  different precursor depending on whether the spectrum was read from mzML or from mzPeak. Every
  `-o x.mzML` export of a multi-precursor spectrum (PASEF, SPS-MS3, MSX) was affected; the archives
  were written in source order and do not change, and mzpeakts, the HUPO-PSI python reader and
  OpenMS read them in that order. Found by the strengthened `tests/multi_precursor_roundtrip.rs`.
- **`tools/corpus_reconvert.py` builds every described dataset with its `convert.flags`.** The flags
  were recorded only for a descriptor that pins `convert.input`. A descriptor with `input: auto`, or
  with no input at all, got a bare host conversion and `--no-vendor` on the box. Three imzML
  demonstrators were published without their `--image`: ltpmsi-chilli, Test_P15_r2 and
  180817_NEG_Thaliana. Eleven archives lack their `--zstd-level 12`, and the lane pins of
  MSV000090203, PXD053710, PXD059353 and PXD073126 never reached the box. Flags are now keyed by
  dataset directory and found through the unit's parents, so a pinned vendor directory's inner
  unit gets them too. Those archives need rebuilding. Pinned by `tools/test_harness.py`
  (`python3 tools/test_harness.py`, offline).
- **A corpus archive's `.built` stamp names what built it, and a recipe change rebuilds it.**
  Stamps used to record the host's version string and nothing about the recipe. The box strips lane
  flags, falls back to `--via-msconvert --tof-grid <mode>`, and under `BOX_AUTOUPDATE=0` skips its
  version check. On the corpus, all 7 lane-pinned archives carried stamps naming a recipe that did
  not build them, 5 of them built by a different lane. An edited `convert.flags` stayed "current"
  until the next converter release. The stamp is now read from the archive's own index: its
  `mzpeak-convert` version, a recipe line hashing the descriptor's whole `convert` block, and its
  `conversion options`. An archive another converter version built is left unstamped and reported,
  and currency needs the recipe to match. Stamps from before this change carry no recipe and count
  as stale; the next converter release rebuilds the corpus anyway. The box's BENCH row names the
  options that ran, reported back by `box_convert_remote.ps1`, instead of the request.
- **`tools/corpus_reconvert.py --box` exits 1 when a box unit did not come back.** Units deferred
  to the box count as skipped, and the box phase only printed `NOT delivered`, so the run exited 0.
  PXD077098's 9.04 GB archive, refused by the relay at `stage=too-big`, ended every rebuild that
  way. The report now prints `BOX NOT DELIVERED` with the units and `box_convert.sh`'s exit code,
  and either one fails the run. An archive that arrived but was left unstamped counts as not
  delivered.
- **The box scripts no longer export `DOTNET_ROLL_FORWARD=LatestMajor` for every unit**
  (`tools/box_convert_remote.ps1`, `tools/box_local_convert.ps1`). The binary sets it itself, for
  Thermo `.raw` only and only when unset (0.9.12). Exported box-wide, it overrode that scoping.
  Once a newer .NET major is installed in the box's `dotnet8` root, every `.lcd` would fail on the
  Shimadzu glue's BinaryFormatter path, and Clearcore2 would run on an unverified runtime.
- **A failed box update no longer aborts the corpus run when the box already runs the wanted
  version.** `box_convert.sh` accepted `have == want` only when the updater was busy or locked. A
  `failed` update fell through to the `BOX_REQUIRE_VERSION=1` hard stop (exit 3, zero jobs) even
  with nothing stale. On 2026-09-02, git's own stderr notice did exactly that: the updater fetches
  before its "current" check. A failure is now accepted when the box reports the wanted version.
  A refused-dirty tree is not accepted, since its exe may be built from uncommitted code under the
  same version string.
- **The box's msconvert fallback keeps a requested `--tof-grid` mode.** `box_convert_remote.ps1`
  drops `--tof-grid <mode>` from its native attempt, and when that attempt failed it appended
  `--via-msconvert --tof-grid auto`. A job that asked for `--tof-grid off` (exact f64 m/z) was
  therefore stored on the bounded-lossy grid whenever the fallback ran. The archive declared this,
  but the requested fidelity was not honoured. The fallback now passes the requested mode, and
  `auto` only when the job named none. No corpus descriptor requests `off` or `on`. The script runs
  only on the box, so this is checked by reading, not run.
- **A box archive over 5 GiB comes back by scp instead of being discarded.** The box returns
  archives through one presigned S3 PUT, which stops at 5 GiB. `box_convert_remote.ps1` checked the
  size only after the whole conversion, then threw the archive away at `stage=too-big`, so
  PXD077098's 9.04 GB Waters TWIMS archive failed every rebuild and was delivered by hand. For a
  local target, the default of `tools/corpus_reconvert.py --box`, the host now asks the box to
  hold such an archive (`hold_oversize`). `box_convert.sh` pulls it through the jump host with
  `scp`, checks its size and md5 against the box's figures, moves it into place and removes the
  box copy; the box also sweeps holds older than two days. An `s3://` target still fails at
  `stage=too-big`, because the `copy_object` publish and the md5 = ETag gate also stop at 5 GB.
  Multipart upload remains a manual route. `tools/test_harness.py` covers the host half; the box
  half runs only on the box.
- **Native SciEX with `-v` no longer fails at its second open (Windows).** `SciexReader::open`
  booted CoreCLR on every call, and hostfxr cannot be initialised again once the first handle has
  been freed. `-v` opens the reader for the inspection report, drops it and opens it again for the
  conversion, so every verbose native `.wiff` conversion and `--to mzml` export should have stopped
  with `initializing CoreCLR for SciexGlue.runtimeconfig.json` (0x80008081) — the failure the box
  recorded for Shimadzu before 0446ea3, with the same netcorehost and dlopen2 versions. The glue is
  now loaded once per process, as the Shimadzu lane does. Not observed (no harness passes `-v`, so
  no corpus archive is affected) and not yet run on Windows; the shape is pinned host-independently
  by `tests/sciex_abi_pin.rs`.
- **The native SciEX lane writes precursors; its MS2 rows are no longer orphans (Windows).** Every
  MSn row the Clearcore2 lane wrote had no selected ion, isolation window or collision energy:
  663,350 rows in the seven native corpus archives (PXD053710 81,000; PXD065872 83,100;
  MSV000090684 51,246; MSV000093587 Sample002 166,040; MSV000095995 MRM_03 15,764; PXD011326
  119,100; PXD071869 147,100), so every SWATH Q1 window and the MRM-HR Q1 were lost. The glue now
  reads what ProteoWizard's ABI reader reads (`SpectrumMetaV2`): a product spectrum's parent m/z and
  charge, and on a Product experiment its isolation width and `CE` parameter. The converter builds
  the precursor from those (`sciex_run::precursor`, tested on every host) and leaves unset what the
  file does not state: no charge when none is given, a target-only window when no width is (pwiz
  writes offsets of 0), and a collision-energy ramp as its two ends (MS:1002013 / MS:1002014) where
  pwiz writes the midpoint. A precursor-ion scan gets none: its fixed mass is a product, which
  mzdata cannot carry. The dissociation method is beam-type CID, pwiz's assumption for WIFF
  instruments, but only where the instrument cannot fragment any other way: a ZenoTOF can also
  fragment by EAD, which Clearcore2 does not report (pwiz's own `.wiff2` EAD test file states
  MS:1003294, where its `.wiff` reader would have written CID), so a ZenoTOF's precursors carry no
  method. The one-shot orphan warning now fires only for an MSn row that states no precursor. The converter and
  the glue now check each other's ABI version when the glue loads: a `SciexGlue.dll` built before
  this change is refused with a message naming both versions instead of failing on a missing
  export, and `RunInfo`/`RunString` are required. **Not yet run on a WIFF**: the box must compare
  Sample002 and MRM_03 with their ProteoWizard twins, and the seven archives need a rebuild to gain
  their precursors. `tests/sciex_abi_pin.rs` holds `src/sciex.rs` and `glue/sciex/Glue.cs` to one
  contract (version literal, struct twins, sizes, exports and their arity).
- **The native SciEX lane declares what its glue changed in the intensities.** Clearcore2 returns
  intensities as f64 and the glue narrows them to the schema's f32: NaN becomes 0, a value beyond
  ±f32::MAX (±Inf included) is clamped to it, and an m/z / intensity pair of unequal length is cut
  to the shorter one. None of it was counted, so no archive could say it had happened. The glue now
  counts all three per spectrum (`SpectrumDataV2`), and the archive's `transformations` gains
  `sciex:nan-intensity-to-zero`, `sciex:clamp-intensity-to-f32` or `sciex:truncate-unequal-arrays`
  for each kind that happened, with a warning giving the counts; `--to mzml`, which has no such
  list, logs the warning. No corpus data are known to trigger them (sampled row groups of Sample002
  and PXD011326 hold no non-integer intensity and none above 121,219). Not yet run on a WIFF.
- **`--help` and the user manual say what the code does.** `--zstd-level` claimed a default of 3 on
  every lane, where the timsTOF ims-compact lanes default to 5. `--agilent-grid` claimed a per-run
  `{c0,c1}` pair, where the lane writes per-spectrum `tof_c0`/`tof_c1`/`tof_calibration_id`
  columns. `--tof-grid` said the native Bruker and Agilent readers take the grid from the vendor
  calibration, which only the ims-compact lanes and `--agilent-grid` do, and called itself mzML-only,
  although every input read through mzdata reaches the fit (imzML, Thermo `.raw`, a TDF read as
  f64), and named its bound `PPM_TOL`, a constant in the source, instead of `MZPC_TOF_GRID_PPM`
  (`docs_drift::help_names_the_variable_not_the_constant`). In the manual, the §4 refusal table
  listed options that are only warned about as refused and missed four real refusals on
  `--via-msconvert` (`--bruker-sdk --no-ims-compact --ims-chunked --no-tims-recalibration`); it now
  has a refused and a warned column, taken from `dropped_flags_for` and `inert_flags_for`, and no
  longer calls the MHDAC lane's `--tof-grid` warning silence. §10 lacked
  `MZPC_WATERS_KEEP_COLLAPSED`, `MZPC_WATERS_PROBE_QUAD` and `TIMSDATA_LIB_DIR`, claimed a variable
  count that no longer held, and said every boolean lever goes through `env_flag()`, which the
  Waters probe lever does not; merged, it listed `MZPC_WATERS_KEEP_COLLAPSED` twice, once with a
  rule the code does not apply (`docs_drift::every_variable_has_one_row_in_section_10`). Drifted
  line-number citations now name functions, and §8 names the test and fixture that already check
  the `C2 = 0` calibration pair against the vendor SDK, instead of a test and fixture that never
  existed. README and the manual gain the native Waters `.raw` row, and README says the test suite
  needs a .NET 8+ runtime. `docs/PLATFORM_SUPPORT.md` no longer shows the Agilent IM-QTOF lane as a
  working scaffold and names the right TSF reader (its compile gates: below); it also no longer
  points at a `BACKLOG.md` #23 that does not exist. The Waters frame size (Capan2 166 → 531 MB) and
  the native SciEX size are recorded as accepted.
- **`-v` no longer opens a native vendor reader beside a conversion, and its report cannot fail the
  run.** The report `-v` prints ran before the lane was chosen and opened the native reader
  whatever was asked for. `-v --via-msconvert` on a `.wiff`, `.lcd` or Waters `.raw` exited with
  the native reader's error (no `MZPC_PWIZ_DIR`, no .NET 8, a file Clearcore2 rejects) and wrote
  nothing. `-v` on a native Agilent conversion ran the MHDAC host over the whole run twice, 2.9 GB of
  temp file each time for a 242 MB Q-TOF `.d`. On SciEX the second open booted CoreCLR again. A
  Thermo `.raw` or a Bruker BAF `.d` was opened twice as well, or opened for `--via-msconvert`,
  which needs neither RawFileReader nor baf2sql. Beside a conversion, through any lane, the report
  now gives the format and says the native reader was not opened. A run without `-o` is only the
  report and still opens it, even under `--via-msconvert`, since no lane runs. On
  Windows a SciEX, Waters or Shimadzu reader that fails to open there is now a `note:` line and the
  inspection exits 0, as the Agilent one already did. Any other report error under `-o` is a
  `note:` as well, and the conversion goes ahead. Pinned by `tests/verbose_inspection.rs` (a TSF
  `.d` whose report fails, `small.RAW` with and without `-o` and `--via-msconvert`, `small.RAW.gz`
  under `-o`, and on Linux and Windows a BAF `.d`) and
  `tests::inspection_opens_a_native_reader_only_when_inspecting_is_the_job`; the Windows branches are
  compiled only by CI.
- **The native Agilent (MHDAC) lane says once when it writes MS2 rows without a precursor**, as the
  SciEX, BAF, TSF, Waters and Agilent-profile lanes already did. The host's `AGL2` output has no
  precursor field, so every MSn row this lane writes lacks a selected ion, isolation window and
  activation, and nothing said so. `docs/PLATFORM_SUPPORT.md` now states the gap and the warning for
  both Agilent lanes; the profile (`--agilent-grid`) lane already warned, but the page did not say
  so. The MHDAC reader is Windows-only, so
  `agl::tests::reader_warns_once_about_ms2_rows_without_precursors` pins the warning by its source
  text.
- **The Agilent host has a deadline and leaves no temp file after a panic, and a
  `MZPC_AGILENT_TMPDIR` that names no directory is reported.** The converter ran
  `AgilentGlueHost.exe` with a bare `Command::output()`, so a wedged MHDAC call could hold the run
  forever, and under `panic = "abort"` the `.bin` and `.part` stayed behind. Now the host runs under
  `MZPC_AGILENT_HOST_TIMEOUT` (seconds, default 7200, `0` = none) and past it is killed and its
  files removed; both temp files are on the panic-hook sweep; and the new wait drains stderr as
  `output()` did. A mistyped `MZPC_AGILENT_TMPDIR` fell back to `%TEMP%` in silence, putting
  gigabytes on the drive the variable was set to avoid; it now warns. The decisions and the wait
  live in the host-compiled `src/agilent_host.rs`, with tests (a `sleep` past its deadline, a 1 MiB
  stderr, the variable parsing); the call site compiles only on Windows CI. Not fixed: a converter
  that is itself killed still leaves the host running (Windows does not end children with their
  parent), because a kill-on-close Job Object needs windows-sys's `Win32_System_JobObjects`
  feature, which the dependency tree does not enable; and a Ctrl+C still leaves the temp file.
- **Documentation that contradicted the code.** `docs/PLATFORM_SUPPORT.md` named the
  `#[cfg(windows)]` modules as Agilent, MIDAC, SciEX and Waters. They are Agilent, SciEX and
  Shimadzu; the Waters reader compiles everywhere and only its dispatch is gated. The page's legend
  also kept a ⛔ symbol that no row uses. The comment on Shimadzu's cached runtime said hostfxr
  refuses a second initialisation in one process. It refuses one only after netcorehost has freed
  the library, when the last handle to it dropped, which is why the runtime is cached.
- **The Shimadzu profile grid declares the bound its fit enforces: `max_error_da: 1e-9`, not
  `5e-10`.** The native `.lcd` lane's `tof_calibration` block has stated 5e-10 Da since 0.9.13, but
  the fit accepts a spectrum when every point rebuilds within `shimadzu_grid::TOL`, 1e-9 Da.
  Refitting HEK_PosOAD1's nine f64 spectra puts 169 of 32,434 points (0.52 %) between 5e-10 and
  5.47e-10 Da off, none past 1e-9; the evidence quoted for 5e-10 ("≤ 0.5 step off the lattice")
  holds for any value by definition. The block now writes the gate itself, and
  `tests/contract_strings.rs` pins both the emission and `TOL = 1e-9`. The two published archives
  (HEK_PosOAD1, Blind_P1_pos_012) keep 5e-10 until reconverted. The lane is Windows-only, so the
  emission is pinned as source text rather than run here.
- **An unzoned Bruker or Agilent acquisition time reaches the `acquisition_time` index block.**
  `fixup_run_metadata` reads what a Bruker `.d` (`GlobalMetadata`) or Agilent `.d` (`AcqData`)
  states for every lane that does not pass it through its own hints: ims-compact, the mzdata lane
  (with its TDF fallback), `--tof-grid`, `--agilent-grid`, and the TSF, BAF,
  `--bruker-sdk` and MHDAC vendor-reader lanes. It discarded the block `run_metadata::apply` returns
  for a clock without an offset, while the log said the clock was recorded, so such an archive had a
  null `run.start_time` and no block. The fixup now returns the block and each of those lanes writes
  it; an mzML export, whose run model holds only a zoned `start_time`, names the dropped clock in a
  warning.
  `--via-msconvert` is not among them: its fixup sees the intermediate mzML, whose run start is
  ProteoWizard's. No corpus archive is affected: every Bruker and Agilent clock in it states an
  offset. Pinned by
  `unzoned_vendor_directory_clock_reaches_the_index` on a synthetic TSF `.d` through the
  vendor-reader lane. USER_MANUAL §8 now tells readers to fall back to
  `acquisition_time.wall_clock` when `run.start_time` is null.
- **The Bruker BAF lane records its run: member digests, instrument, software and acquisition
  time.** It passed no run metadata at all, and `fixup_run_metadata` recognised only a non-empty
  `analysis.tdf`/`.tsf` or an Agilent `AcqData`, so the two corpus BAF archives (FM_1-1_01_20254,
  NreB_PAS_DECONV) named only the `.d`, with no MS:1000569 digest, no software, no start time, and an
  instrument configuration holding a valueless `MS:1000031` (the writer's CvMapping placeholder for a
  configuration with no model term). The directory now yields `analysis.baf`, `analysis.baf_idx` and
  `analysis.baf_xtr` with their SHA-1s on any host (`vendor::bruker_baf_members`, also behind a 0-byte
  `analysis.tdf` stub), and the lane reads the baf2sql cache's `Properties` table as ProteoWizard
  does: the raw `InstrumentFamily` code becomes the PSI-MS series term ProteoWizard arrives at
  through `translateInstrumentFamily` and then `translateAsInstrumentSeries` (1–2 micrOTOF; 6–8,
  maXis/impact/compact, maXis series; 512 apex; 513 solarix), plus `InstrumentSerialNumber`,
  `AcquisitionSoftware` + version and `AcquisitionDateTime` (`vendor::baf_properties_metadata`).
  Any other family code, and a cache whose `Properties` table is missing or unreadable, gives the
  generic `MS:1000122` Bruker Daltonics instrument model, so the valueless placeholder is gone
  either way. Pinned by `baf_directory_members_are_digested`,
  `baf_properties_state_the_series_their_family_code_names` and
  `baf_directory_members_are_digested_in_the_archive`. The `Properties` read runs only where
  baf2sql exists (Windows, Linux) and is unverified against a real cache; CI compiles it.
- **Every transformation row 23 of the review found undeclared is now declared when it happens,
  from a count.** `--ims-chunked` sorts each frame's points by TOF across mobility scans and now
  declares `sort-by-mz` from the native reader's count of frames that sort changed; USER_MANUAL §8
  had called it undeclared "on purpose", against the owner's no-silent-reorder decision.
  `--bruker-sdk` re-sorts each mobility-major TDF frame by m/z and declares it from the reader's
  counter, read over the written spectra only (`reader_counters_count_written_spectra_only`).
  `--agilent-grid` declares `agilent:drop-zero-samples` only when its reader dropped a zero sample or
  an all-zero scan, declares a new `agilent:intensity-f32-rounding` when a count above 2^24 was rounded
  into Float32 (logged only until now), and marks the archive `partial` when `MSProfile.bin` ends
  before its scan records, also under an `MZPC_MAX_SPECTRA` cap that stopped nothing
  (`agilent_grid_declares_what_its_reader_counted`). The Agilent MHDAC host
  counts spectra whose m/z and intensity arrays it cut to one length, reports both that and its
  NaN/Inf count in a `[count key=value]` tag, and the lane declares `agilent:truncate-unequal-arrays`
  and `agilent:nonfinite-intensity-to-zero` (`agl::host_counts`, pinned on host). The native Waters
  lane writes a `waters_functions` block on every run (the skipped, SONAR and collapsed functions and
  the lock mass lived only in `waters_drift`, which a run without drift bins never gets), counts a
  function whose scan count MassLynx cannot return among the skipped ones (it was only logged),
  declares
  `waters:drop-functions` and `waters:sonar-summed`, and reads `MZPC_WATERS_KEEP_COLLAPSED` once
  through `env_flag`: with `=0` it used to skip the collapsed functions while reporting them written.
  A Shimadzu run under `MZPC_SHIMADZU_COARSE_MZ=1` names the coarse `Mass` field in
  `mz_calibration.source`. The Agilent MHDAC, Waters, Shimadzu and `--bruker-sdk` lanes are
  Windows/Linux-only: their decision logic is host-tested, their wiring compiles on CI only.
- **The index rebuild above resolves each `<index>` section against its own list.** It looked ids
  up in one map for spectra and chromatograms, but mzML ids are unique only within their list: with
  `tiny.pwiz.1.1.mzML`'s chromatogram `tic` renamed `scan=19`, the spectrum's entry pointed at the
  chromatogram and both lanes exited 1 with "source declares 4 spectra but only 0 were read", where
  0.11.5 had lost only the chromatograms. An `<offset>` whose id its list does not carry still keeps
  the value the source wrote, now with a warning. The `<chromatogramList count>` check also stops
  scanning backwards at `</spectrumList>`, so an mzML without chromatograms is no longer read end to
  end on every conversion. Pinned by `rebuilt_index_resolves_each_section_against_its_own_list` and
  `declared_chromatogram_count_stops_at_the_end_of_the_spectra`.
- **`--ims-chunked` is no longer dropped in silence when a timsTOF run falls back to mzdata.** On a
  TDF timsrust cannot decompress (newer timsTOF, 5.1.x) the ims-compact lane converts through the
  standard mzdata lane instead, which writes f64 m/z and has no chunked TOF layout; the flags had
  been checked against the ims-compact lane, which honours `--ims-chunked`, and never again. The
  fallback now checks them against the standard lane, where `--ims-chunked` is listed as inert, so
  it is warned about like every other inert flag — as it now also is on a TDF under
  `--no-ims-compact`, on any other standard-lane input and on the native vendor readers. Pinned by
  `ims_chunked_is_inert_on_the_standard_lane`; the fallback itself needs a TDF timsrust cannot read,
  which no committed fixture is.
- **Chromatogram times are stored in minutes on every lane, and `--rt` cuts chromatograms at the
  time it names.** `chromatograms_data` declares one unit for `point.time`. The spec leaves it to the
  writer and recommends minutes, the unit spectrum and wavelength times must have; the vendored reader
  labels every time array with it; the validator does not check it; mzPeakViewer reads every stored
  chromatogram time as minutes without looking at it. On the mzML lane the column took its unit from
  the source's chromatograms, which ProteoWizard writes in seconds, while the TIC and BPC synthesized
  beside them were stored in minutes: `tiny.pwiz.1.1.mzML` declared `UO:0000010` over TIC points at
  0.7008 and 5.8905, and the viewer drew the source's `sic` (0–9 s) as 0–9 min. A chromatogram time
  in seconds or milliseconds, a source chromatogram's or a HyStar device trace's (below), is now
  divided into minutes before the facet's schema is sampled and when it is written, so the column
  declares `UO:0000031` on every lane. The division is a 64-bit float and not bit-exact, so the
  archive declares `chromatogram-time-to-minutes` in `transformations` when it changed a stored time.
  A time array that states no unit is stored as given under the minutes label. `--to mzml` from an
  mzML keeps the source's seconds; an archive → mzML export writes minutes. `--rt`, a window in
  minutes like `spectrum.time`, is converted into each chromatogram column's declared unit before
  truncating: it had compared minutes with the stored values, so on a seconds column `--rt 0-0.05`
  kept the `sic` points up to 0.05 s instead of 3 s. Seconds columns are what mzML-lane archives built
  by 0.11.5 and earlier have (no published corpus archive: all 201 declare minutes). Those archives
  also hold their synthesized TIC and BPC in minutes under the seconds label, and `--rt` cuts those
  two traces at 60 times the times it names (`--rt 0-0.05` on `tiny.pwiz.1.1` converted by 0.11.5
  keeps the TIC point at 0.70 min): rebuild such an archive before relying on `--rt` to truncate its
  chromatograms. mzML-lane archives with source chromatograms change on reconversion (their times
  ÷60, the entry declared). Pinned by `tests/chromatogram_time_unit.rs`,
  `tests::chromatogram_times_are_stored_as_64_bit_minutes` and
  `tests::an_rt_window_reads_a_seconds_column_in_its_unit`.
- **`--sample` is recorded like every other option, warned about where it is inert, and accepted
  by `--config`.** It was copied into the SciEX lanes' setting without being counted as given, so
  `--sample 3` on a Thermo `.raw`, an mzML, a timsTOF run or an archive exited 0 without a word;
  on anything but a SciEX `.wiff` it now warns that it cannot change the output. `--config`
  promises every option but rejected `sample:` as an unknown field since the flag arrived in
  0.11.3; it is a config key now, merged under the command line like the others, and `sample: 0`
  is refused as clap refuses `--sample 0`. The `--help` text no longer names an unreleased
  version. Pinned by `sample_is_warned_inert_off_a_wiff` and the extended
  `file_config_accepts_the_six_promised_keys`.
- **`--agilent-grid` declares `spectrum_index` again.** 0.10.1 (5692603) rebuilt the lane's
  hand-made data schema with `tof_index` and intensity but without the index column every other
  hand-built TOF schema declares. The writer then routes each batch's index column through
  `route_unexpected`, which panics on a column no array metadata describes, and the release build
  aborts: by reading, on the first spectrum of every `--agilent-grid` conversion since 0.10.1 —
  no corpus `.d` decodes on this lane, so none was ever run. The schema is declared once, in
  `agilent_grid_writer_builder`, and `agilent_grid_schema_writes_a_gridded_profile_spectrum` writes
  one gridded profile spectrum through it without a `.d`.
- **An archive → mzML export reads each spectrum once.** It first read every spectrum's metadata to
  find the survivors, then read the survivors again in full, and it did so without a filter too:
  that first pass alone took 265 s for the 32,700 spectra of MSV000099123's `…_8225.mzpeak`.
  Without `--rt`/`--ms-level` the survivors are now simply every spectrum (up to
  `MZPC_MAX_SPECTRA`); with them they come from one scan of `spectra_metadata`'s `time` and
  `ms_level` columns, the predicate the `.mzpeak` filter lane already applies. The export was
  compared byte for byte before and after that change, on the committed fixtures and on corpus
  archives, filtered and not; entries above change what an export writes (a filtered one cuts its
  chromatograms to `--rt`, every one states chromatogram times in minutes).

### Changed

- **One archive epilogue, one mzML epilogue, one `msconvert` invocation, one TOF axis field, one
  `codec: "tof-grid"` block builder and one ims-compact array constructor (M17, M28).** Six copies
  of "flush Parquet, write the index blocks, embed the vendor side-files, embed images/SDRF, close
  the ZIP, rename the temporary" had drifted apart — one lane dropped the `acquisition_time` block,
  another applied a different vendor-embed rule, and `--sdrf` on `--tof-grid` silently embedded
  nothing until 0.9.13. Those data defects were fixed in the same cycle; this removes the copies
  that produced them. A lane now chooses only what genuinely differs: its ordered index blocks,
  whether a vendor policy applies, and whether it takes `--image`/`--sdrf` (an `Option`, because
  `embed_into_archive` also auto-discovers an `<input-stem>-opticalimage.*` sibling, so an empty
  list on the lanes that refuse both flags would start embedding files they never embedded). The
  four mzML export lanes end in `finish_mzml`, which takes the writer BY VALUE, so "close the sink
  before the rename" — a `.mzML.gz` writes its gzip trailer when the encoder drops — is structural
  instead of a comment beside a hand-written `drop(w)`. The four `codec: "tof-grid"` blocks are
  built by `tof_grid_block(model, MzReconstruction)`, whose enum carries the bound
  (`BoundedLossyPpm`, `WithinVendorRoundingDa`), so a bounded claim can no longer be written
  without the number that makes it mean something — the Shimadzu profile lane once shipped with
  neither `lossless` nor `mz_reconstruction`, and later with a `max_error_da` its fit never
  enforced. The three real ims-compact builders and the synthetic sample that materialises the
  `--ims-chunked` schema now share one array constructor, so the "same ArrayType + dtype + unit or
  the arrays spill to `auxiliary_arrays`" contract is compiler-enforced rather than a comment.
  **No archive byte, no exported-mzML byte, no index block and no exit code changes**: the mzML,
  Thermo, `--tof-grid`, m/z-lattice, PDA/UV, ims-compact, `--ims-chunked`, TDF-as-f64, filter and
  native-TSF lanes were all compared against 0.11.5 output and are equivalent. The one
  user-visible difference is a message: `--via-msconvert --to mzml` now prints the fuller
  "msconvert not found … Install ProteoWizard and put msconvert on PATH … (Windows, or Wine.)"
  the mzPeak lane already used. Not collapsed, because the copies are not the same thing: the four
  mzML prologues (they differ in whether they copy the reader's metadata, whether they open the
  spectrumList, and whether the count is exact or an upper bound), the three ims-compact spectrum
  builders, and the seven probe/observe loops (caps of 6/16/64, different filters, one two-phase,
  one undoing a side effect of probing). The `--agilent-grid` and native-SCIEX epilogues cannot run
  on a host without Windows or an Agilent profile `.d`: CI compiles them, the box runs them.

- **`tools/corpus_reconvert.py --box` returns box archives to the host; publishing to S3 is
  opt-in (`--publish-s3`).** The default named each unit's durable corpus key as the box target,
  and `box_convert.sh` copied the verified object onto `s3://v09/...`, the public distribution
  bucket, before any validator had run, always with `--overwrite`. Only a remembered
  `--no-s3-first` prevented it. Now the archive comes back beside its raw through the transient
  relay slot, and `--publish-s3` restores the old route. `--no-s3-first` is still accepted and does
  nothing. The release-day sequence is `tools/corpus_reconvert.py --box`, then host validation,
  then publishing from the corpus repository (`scripts/update.sh`).
- **Float m/z in a point-layout facet is written BYTE_STREAM_SPLIT instead of dictionary-encoded,
  and reads back bit-identical.** The vendored writer had the switch, `shuffle_mz`, but no lane set
  it, and it could not have worked: the dictionary is on for every column, and Parquet then uses an
  explicit column encoding only as the dictionary's fallback. The rule now turns the dictionary off
  for the column too, and applies only to point facets. The ordinary lane, the mzML `--tof-grid`
  lane, the native SciEX grid lane and the shared vendor-reader lane (Shimadzu, Waters, Agilent,
  Bruker BAF/TSF) set it. The native SciEX grid archives gain most, because their off-lattice f64
  minority is such a column: 409 MB, 42 % of the archive, on MSV000093587 Sample002. Re-encoded
  whole with pyarrow the way the writer now writes it, that column drops to 298 MB (−111 MB, −11.5 %
  of the archive), and PXD011326's from 240 to 168 MB (−72 MB, −5.9 %). The native lane itself runs
  only on Windows, so those sizes await a box conversion. Converted on macOS before and after, the m/z
  column shrinks 22–48 % under `--layout point` on eight instruments' mzML, Thermo `small.RAW`, a TDF
  `--no-ims-compact` subset and LA-ESI imzML, 10 % on LTP imzML, 76 % on the example imzML's f32 m/z,
  and 21 % as the f64 fallback beside the m/z-lattice fixture. No data facet grew, and every Parquet
  member decoded bit-identical to its predecessor; mzpeakts' parquet-wasm 0.7.1 decodes the new
  columns bit-identically to pyarrow. Chunk facets — the default layout, and so most of the corpus —
  keep their bytes: their `mz_chunk_*` boundary columns would shrink by about 1 % of the facet, left
  for a separate decision. The chunk-capable integer axis that would take the SciEX minority to about
  2–3 B per point is not built: the remaining size is accepted. Pinned by
  `point_layout_float_mz_is_byte_stream_split` in `tests/data_facet_compression.rs`.
- **The ignored tests run, and no test that runs by default passes without asserting.** Of the six
  `#[ignore]`d tests, four now run by default on every platform, on data already in the repository:
  `by_id_reads_the_peaks_facet_on_a_centroid_only_archive` on the committed centroid-only fixture
  instead of a 59 MB corpus mzML; `random_access_to_empty_spectrum_does_not_abort` converts that
  fixture's genuinely empty spectrum to the point layout and asserts it comes back found and empty
  while its neighbours keep their peaks (its corpus walk opened about 3 GB of archives and never
  checked); `fractional_scan_number_moves_mobility` loads PXD078573 9629.d's calibration row through
  `from_tdf` from an in-memory table and asserts the 1/K0 values its corpus version printed,
  exactly; and `mzml_output_preserves_srm_chromatograms` writes its chromatogram-only mzML in the
  test and checks the selected-ion trace's id, point counts and intensities at each hop, plus
  exactly one TIC and one base-peak trace in each mzML — it had pinned a corpus archive whose
  contents had drifted, and compared counts.
- **Eight tests that printed `skipping`, or nothing at all, and passed wherever the corpus was
  absent — CI included — now run on 1.3 MB of committed public fixtures** (sources in
  `tests/fixtures/README.md`): both `gridded_spectrum_summaries` tests and
  `tof_grid_subpath_embeds_sdrf` (the ProteoWizard SWATH mzML, gzipped), the Agilent scan-record
  polarity test, and the Waters, Shimadzu and two Agilent run-metadata tests. `tests/fixtures/**` is
  marked `-text`, so a Windows checkout keeps every fixture byte-identical — git's autocrlf would
  otherwise rewrite `tiny.pwiz.1.1.mzML` and invalidate its indexedmzML offsets.
- **The eight tests that genuinely need data too large to commit are `#[ignore]`d, with the
  reason,** so CI reports them as not run rather than as passed: the two ims-compact tests, the
  `--ims-chunked` family test and the two `tests/tdf_*` tests (2485.d, 142 MB), the TSF pin (the
  corpus holds no TSF acquisition, and the private runs it was checked against cannot be committed),
  and the two lane-parity tests (pairs
  built on the Windows box). The ims-compact pair is pinned to 2485.d — a sorted walk of the corpus
  had silently switched it to a 1.7 GB run — and now removes its scratch, which left about 5–7 GB in
  `$TMPDIR` per run; `unexpected_and_stale` no longer passes on an empty or mistyped pair directory;
  and the TSF pin refuses a directory that is not a TSF run.
- **One gate for the corpus tests** (`tests/common/corpus.rs`, shared by the unit and integration
  tests): `MZPEAK_CORPUS`, else `~/Claude/mzpeak-example-data/data`. A missing fixture prints
  `SKIPPED` straight to stderr, and `MZPC_REQUIRE_CORPUS=1` turns it into a failure. The TSF and
  lane-parity pins skip the same loud way when their own variable is unset — no corpus can supply
  those inputs, so they skip even under `MZPC_REQUIRE_CORPUS=1` — and fail on a path that does not
  exist. The gates had disagreed: some read only `$HOME`, and several returned without a word.
- **`ims_compact_is_frame_preserving` and `contract_ims_compact_calibration_keys` no longer share a
  scratch directory.** Both used `mzpc-test-{pid}` and extracted the same facet names, so in a
  parallel run one truncated the Parquet file the other had just opened ("Parquet file too small.
  Size is 0"); run one at a time they passed.
- **The `FrameMsMsInfo` → precursor mapping behind the 0.11.3 TSF precursors is pinned on an
  in-memory table** (`bruker_tsf::msms_tests`), since no TSF acquisition is available for the
  end-to-end pin.
- **CI saves Rust caches only from `main`, and the release workflow saves none.** The repository's
  Actions cache stood at 10.58 GB against GitHub's 10 GB limit, 13 of its 17 entries (7.0 GB) being
  release-build caches saved by pull-request dry runs, a backfill dispatch and a tag build. The
  Windows jobs now share one cache, which only the `windows` job saves.
- README: run the suite with `cargo test --release`, as CI does; the vendored writer's
  `debug_assert`s can fail a plain debug run on inputs the release build handles.
- **One builder for the `MS:1000569` SHA-1 source-file param** (`run_metadata::sha1_param`, review
  M15). `waters_meta.rs` kept a private copy and `main.rs` built the same param inline twice (the
  Shimadzu pre-open digest and the single-file digest of the run-metadata fixup). The emitted values
  are unchanged: the index metadata of `tiny.pwiz.1.1.mzML`, `tiny_centroid_only.mzML`, a
  `sourceFileList`-less mzML (the fixup's own digest) and 2485.d capped at 20 frames (the
  member digests) is identical before and after.
- **The filter lane has tests.** `tests/filter_lane.rs` is the first for `src/filter.rs`: on
  `tiny.pwiz.1.1.mzML` converted in the test, `--ms-level 2` keeps one spectrum and nulls its
  `precursor_index`; `--rt 0-0.0001` keeps one spectrum, the chromatogram points inside the window and matching
  `number_of_data_points`; both again through `-o f.mzML`; `--rt` open bounds (`10-`, `-30`) and
  refused ranges (`5-1`, `a-b`). It also pins the four filter-lane fixes above: `pda_uv.pwiz.mzML`
  filtered with `--ms-level 1 --sdrf`, and `drop_aux_refuses_to_remove_a_core_facet`. Each test
  owns its scratch directory, so the `mzpc-test-{pid}` race above cannot recur there.
- **The Thermo `.raw` lane is tested.** Nothing exercised it before, although CI installs
  .NET 8 for this reader. The untested parts were the `vendor_scan_trailers`,
  `vendor_status_log` and `vendor_scan_trailers_wide` facets (`src/thermo_trailers.rs`,
  `src/thermo_status.rs`), their embedding, and the Thermo-only `DOTNET_ROLL_FORWARD`
  default (0.9.12). `tests/thermo_raw.rs` converts `tests/data/small.RAW` with the built
  binary, runs by default and needs no corpus. The file is mzdata's 48-spectrum LTQ FT run
  (Apache-2.0, 1.5 MB; provenance in `tests/fixtures/README.md`). `DOTNET_ROLL_FORWARD` is
  removed from the child's environment. The test asserts 48 spectra, trailer ordinals 0–47,
  a non-empty status log and one wide-trailer row per spectrum. On a host without .NET 8
  the conversion depends on that default: with `DOTNET_ROLL_FORWARD=Disable` it fails with
  "It was not possible to find a compatible framework version". With .NET 8 installed, as
  on CI, that part passes either way.
  `thermo_status::tests::sanitize_label_collapses_runs_and_trims` pins the wide facet's
  column names (`Ion Injection Time (ms):` → `Ion_Injection_Time_ms`, `::` → `col`).
- **The manual is checked against the binary and the tree.** `tests/docs_drift.rs` fails in five
  cases:
  - an option `--help` prints has no row in §4's option table (a mention in the refusal table or
    in another row does not count);
  - a `FileConfig` key is missing from §5's example;
  - an `"MZPC_…"` name quoted in `src/`, `vendor/` or `glue/` is missing from §10 (against the
    manual before this change it fails on `MZPC_WATERS_KEEP_COLLAPSED` and `MZPC_WATERS_PROBE_QUAD`);
  - a variable has more than one row in §10;
  - `--help` names the internal `PPM_TOL` rather than `MZPC_TOF_GRID_PPM`.
- **Windows CI builds the .NET glues before it runs the tests, and opens a glue again after a
  reader was dropped, in a process of its own.** `cargo test` ran before `dotnet build`, so no test
  could load a glue, and no push or pull-request job ever started one: the `-v` double boot that
  broke every verbose Shimadzu conversion before 0446ea3 shipped with CI green. The new step runs
  `shimadzu::tests::a_reader_opens_again_after_one_was_dropped` alone, with `MZPC_SHIMADZU_GLUE`
  set and no vendor DLL: each open boots the glue and then fails in its `Open`, so reaching that
  error twice proves the second start. It cannot share the `cargo test` process, where another
  glue or a Thermo boot keeps hostfxr loaded and hides the bug, so it is `#[ignore]`d there, and the
  step fails if the test did not run. Only CI can execute it. The workflow header no longer claims
  that native vendor conversion stays out of CI: the manual `sciex-native-zeno` job does it.
- **The .NET 8 end of support, 2026-11-10, is written down, and the BinaryFormatter note no longer
  overstates .NET 9.** The Shimadzu glue README and csproj said .NET 9 removes `BinaryFormatter`
  "outright", so a retarget needs a vendor DLL that does not use it. The in-box implementation does
  throw on .NET 9 and later, but Microsoft's unsupported `System.Runtime.Serialization.Formatters`
  package, together with the switch, restores a working one. Whether that holds inside a component
  loaded through hostfxr is untested. Decided for now: the SciEX and Shimadzu glues stay on
  `net8.0`, and `docs/PLATFORM_SUPPORT.md` states the date and what it means.
- **Output change: `transformations` lists what was applied to the archive, not what was
  configured** (review D15). The writer now counts, per spectrum facet, the spectra its zero-run
  mask shortened, the chunks it stored with numpress-linear, and the spectra its m/z re-sort
  backstop reordered (`MzPeakWriterType::spectrum_signal_tally`, a vendored patch), and every lane
  derives `zero-run-mask`, `numpress-linear` and `sort-by-mz` from those counts. Until now
  `zero-run-mask` was written on every lane and `numpress-linear` whenever the codec was chosen:
  103 corpus archives declared the mask with no profile spectrum, and 32 declared numpress with no
  numpress chunk. The writer's backstop was never declared at all, although every native lane
  relies on it. On `tiny.pwiz.1.1.mzML` the list is now
  `["numpress-linear", "sort-by-time", "chromatogram-time-to-minutes"]` (its one profile spectrum holds
  no zero run; its MS1 spectra arrive out of time order, so the writer re-sorts the synthesized TIC and
  base-peak traces; its `sic` is in seconds) and `["sort-by-time", "chromatogram-time-to-minutes"]`
  with `--no-numpress`;
  `writer_counters_decide_the_writer_level_transformations` pins the mask, the backstop and the
  empty list on the vendor-reader seam. The two lane entries still derived from configuration are
  counted as well. `shimadzu:span-trim` now comes from the gridded spectra whose zero pad the profile
  route actually left out; it was declared whenever the run-wide grid step was found, even if no
  spectrum was gridded or padded (`span_trim_is_declared_from_the_written_routes`). A native Waters
  archive's `sort-by-mz` comes from the reader's count of frames whose interleaved bins the sort
  moved; it was declared whenever a function had drift bins
  (`a_frame_counts_as_re_sorted_only_when_its_order_changed`). Its `waters:sonar-summed` comes from
  the reader's count of written scans read as a SONAR function's bins summed, not from the function
  table, which declared it for a run cut by `MZPC_MAX_SPECTRA` before any such scan; and the MHDAC
  host now exports only the scans that cap lets the converter write, so its `[count …]` tags count
  the rewrites of the archive's spectra (`reader_counters_count_written_spectra_only`,
  `glue_writes_what_this_parser_reads`). The writer's two other re-sort backstops are counted as
  well: a chromatogram it re-sorted by time declares the new `sort-by-time`, a wavelength spectrum it
  re-sorted by wavelength the new `sort-by-wavelength`; both reordered stored data undeclared
  (`writer_backstops_declare_chromatogram_and_wavelength_re_sorts`). Every entry name is pinned
  where it is declared (`tests/contract_strings.rs` over `main.rs`, `agl.rs` and `waters.rs`), and so
  are the `[count …]` tags the Agilent host writes in `Glue.cs`. A rebuilt corpus archive drops the
  entries that did not happen; the existing entry names are unchanged.
- **Output change: every vendor directory input embeds its side-files, under one rule, without the
  vendor's raw signal files** (`embed_vendor_members`). The vendor-reader and mzdata lanes embedded
  only Bruker TDF/TSF directories while `--agilent-grid` and ims-compact embedded any directory
  themselves, so a BAF `.d`, an Agilent `.d` on the MHDAC lane and a Waters `.raw` got no `vendor/`
  members and no `vendor_files` manifest, `--aux` did nothing on them without a word, and
  USER_MANUAL §8's "embedded by default" was false for BAF (corpus: FM_1-1_01_20254 and the Agilent
  S25 archive hold 0 vendor members). They now follow the lane's policy like every other directory:
  preserve by default, the ims-compact `*_bin` drop, `--aux` on top. Preserving everything would have
  grown each rebuilt archive by its vendor directory (FM_1-1 799 MB beside a 109 MB archive, S25
  253 MB, FM_01_Pos 1.37 GB, Capan2 1.10 GB, sFtsk_2 2.02 GB), so the built-in policy drops the raw
  signal files, by name in any letter case: BAF `analysis.baf` with `_idx` and `_xtr`, DataAnalysis's
  `*.ami` views and FTMS `ser`/`fid`; Agilent `MSProfile.bin`, `MSPeak.bin` and `IMSFrame.bin`; Waters
  `_FUNC*.DAT`, `_FUNC*.IDX` and the compressed ion-mobility `_func*.cdt`/`_func*.ind`. What stays
  embedded measures 0.38, 1.85, 111.6 (the 109 MB `MSScan.bin`), 0.34 and 2.18 MB on those five, and
  9.8 MB on NreB_PAS_DECONV (its `*.mcf`). Kept by decision: Agilent `MSScan.bin` (the MSn precursor
  fields no lane decodes) and `MSMassCal.bin`, `*.cg`/`*.cd`, `*.mcf`, Waters `_FUNC*.STS`, `_CHRO*`
  analog traces and `_mob/`, and the timsTOF `*_bin` on the f64 TDF/TSF lanes, as through 0.11.5.
  What the dropped files hold beyond the archive (the BAF profile unless `--representation profile`,
  the MassHunter representation a lane did not read, the Waters functions not written as spectra) is
  in no default archive; each drop is recorded in `vendor_files`, and `--aux '<glob>=embed'` keeps a
  file. `--agilent-grid` archives, which through 0.11.5 embedded `MSProfile.bin` and `MSPeak.bin`
  beside the grid they store, no longer do. An `--aux` glob now also matches a file's path inside the
  directory (`AcqData/MSProfile.bin`, the spelling USER_MANUAL §8 gave, which matched nothing). The
  other default drop is baf2sql's `analysis.sqlite`, which the BAF reader itself creates inside the
  `.d`. `--aux` on a single-file input now logs that it is inert. Pinned by
  `vendor::tests::vendor_signal_files_are_dropped_unless_asked_for`,
  `tests::a_vendor_directorys_signal_files_stay_out_of_a_default_archive` (synthetic Waters, BAF and
  Agilent directories through the embed) and
  `every_vendor_directory_embeds_its_side_files_and_aux_on_a_file_is_inert`.
- **mzML-lane archives hold ProteoWizard's ids decoded.** ProteoWizard writes ids as XML names and
  escapes each byte a name may not hold as `_x00hh_`, so `run.id` came into the archive as
  `Experiment_x0020_1` (`tiny.pwiz.1.1.mzML`), `En_PPY-3_phenylpyruvic_x0020_acid_10NG_10ul` or
  `_x0031_2_80` for a leading digit — 47 of the 201 published archives — and 7 of them carry
  escaped software ids too (ltpmsi-chilli's `MassLynx_x0020_software`, six ProteoWizard Shimadzu
  examples' `Shimadzu_x0020_software`). A run or software id in an mzPeak index is a plain string,
  and the native lanes write the plain stem. The mzML and imzML lanes now decode `run.id` and the
  software ids on copy, with the processing methods and instrument configurations that reference a
  software id, so every
  reference still resolves. A non-ASCII name is escaped one UTF-8 byte at a time and decoded as
  UTF-8: three of those archives' `_x0032_0140312__x00e5__x0085__x00ad_mix_column_1…` becomes
  `20140312_六mix_column_1 (scheduled) 一个试`, and a run of escapes that is not UTF-8 stays as
  written. Ids from the Thermo and TDF readers, which name the run after the file, are left alone,
  and so are an mzML-lane archive's other ids: its sample, scan-settings and data-processing ids keep
  ProteoWizard's escapes (`tiny_x0020_scan_x0020_settings`).
  The mzML exports keep the escaped software ids, which an mzML id (an XML name) needs; mzdata's mzML
  writer numbers the run itself. `tests/lane_metadata_parity.rs` compares both keys decoded with the
  converter's own decoder (`src/pwiz_id.rs`), so archives built before and after compare alike; the
  copy it had kept never decoded an escape. Pinned by `pwiz_escaped_ids_are_decoded`,
  `mzml_lane_archive_decodes_pwiz_ids_and_mzml_export_keeps_them` and
  `a_thermo_run_named_like_an_escape_keeps_its_stem`; the published archives change on reconversion.
- **The `--ims-chunked` one-family pin also runs without the corpus.** The regression test for the
  data facet's layout family needed the 142 MB 2485.d and so never ran in CI. The family is fixed
  when the writers are built, so `ims_chunked_spectrum_facets_share_one_family_without_the_corpus`
  drives `write_ims_compact_archive_impl` with two synthetic frames. The data facet takes the peak
  facet's chunk fields from the existing `ArrayBuffersBuilder::dtype()`, and the `fields()` accessor
  added to the vendored writer for it is gone again.

### Removed

- **`finish_with_vendor_and_aux` and `finish_tof_grid_archive`,** the two half-shared archive
  finishers, folded into `finish_archive` with the four inline copies (above). The TOF-grid one's
  calibration half survives as `tof_grid_calibration_block`, keeping the `lossless` /
  `mz_reconstruction` rationale beside the JSON it explains.
- **The Agilent MIDAC (ion-mobility) scaffold: `src/agilent_midac.rs`, `glue/agilent_midac/` and
  `MZPC_AGILENT_MIDAC_GLUE`.** It had never opened a file and could not: its probe booted CoreCLR
  and dropped it, and the reader then booted it again, the reload hostfxr refuses (0x80008081). It
  was still dispatched for every IM-QTOF `.d`, built and asserted by the Windows CI job, and shipped
  in the Windows release archive, where the glue beside the executable made the probe run. An
  IM-QTOF `.d` (`AcqData/IMSFrame.bin`) gets the same refusal as before, without that boot:
  `is an Agilent IM-QTOF run … convert this run with --via-msconvert`, which the box harness routes
  to msconvert. Native ion mobility would read MIDAC through the out-of-process net48 host pattern.
- **`glue/waters/`, the C# Waters glue that was never wired (817 lines).** No code path loaded
  `WatersGlue.dll` or read `MZPC_WATERS_GLUE`: the Waters lane calls `MassLynxRaw.dll`'s C exports
  through `libloading`. The two box scripts no longer export that inert variable.

## [0.11.5] — 2026-09-09

### Fixed

- **An omitted selected-ion m/z is written as `null`, not `0.0`.** mzdata's `SelectedIon.mz`
  is a plain `f64`, so a source that does not report `MS:1000744` handed the writer a `0.0`
  that no consumer could tell from a measured value. Bruker diaTracer mzML routinely omits
  the term, carrying only charge and peak intensity. Every consumer that prefers a *present*
  selected-ion m/z over the isolation-window target then worked from precursor m/z 0:
  measured on a 3,086,644-spectrum diaPASEF run, FASTag returned **0 tags where the same run
  as mzML gives 62,347,705**, with exit code 0 and no warning. `null` is how the spec spells
  "absent" (docs/layouts/metadata-tables.md, *Null semantics for metadata*), and it is
  already what this writer does for `intensity`, `ion_injection_time` and `ion_mobility`.
  A stated m/z is unaffected. Archives written before this fix are readable either way:
  mzpeak-openms 929650f treats a stored `0.0` as absent.

## [0.11.4] — 2026-09-09

### Added

- **Homebrew on macOS.** The tap lives in this repository, so a released build installs
  without a Rust toolchain:

  ```sh
  brew trust --cask okohlbacher/mzpeak/mzpeak-convert
  brew tap okohlbacher/mzpeak https://github.com/okohlbacher/mzPeakConverter
  brew install --cask okohlbacher/mzpeak/mzpeak-convert
  ```

  Homebrew 6 loads nothing from a third-party tap until it is trusted, and a repository
  not named `homebrew-mzpeak` needs its URL given to `brew tap` — hence all three names
  in full. A `v*` tag now builds both macOS architectures (`x86_64` cross-compiles on the
  arm64 runner in ~90 s, so no Intel runner is needed), publishes each archive with a
  `.sha256` sidecar and repoints the cask at them (`.github/workflows/release.yml`,
  `tools/update_homebrew.sh`). Homebrew quarantines every cask download and macOS kills a
  quarantined binary that carries no Developer ID, so the cask strips that attribute from
  the executable it installs and its caveats say so; signing and notarizing the release
  would let that stanza go, and the workflow marks where that belongs, including the
  entitlements the .NET-based Thermo reader needs. A formula was prototyped and dropped:
  in one tap it needed a second `brew trust`, collided with the cask on `bin/mzpeak-convert`,
  and its `on_macos`-nested URL made `brew tap` fail validation outright.

### Fixed

- **Waters MSe on Xevo: the elevated-energy ramp is read from the method text.** Xevo MSe methods
  state it as `MS Collision Energy Low (eV)` / `MS Collision Energy High (eV)` under a `TOF PARENT
  FUNCTION` section, not as the Synapt's `Transfer Collision Energy Ramp Start/End (eV)`; the 0.11.3
  corpus archive of PXD052561 (`20231129_NM4_Xevo_MSe.raw`, 65–75 eV) therefore carried no
  MS:1002013/1002014 on its 1,358 MSe precursors. Both spellings are read now.

## [0.11.3] — 2026-09-09

**Output change.** The native lanes now write run metadata they used to drop (below), the Bruker
TSF lane writes precursors, and the SciEX native lane refuses MRM/SIM dwell runs. Archives of
those lanes written by 0.11.2 are not current; the corpus is rebuilt once with the next release.

### Added

- **Run metadata the vendor states, read natively (`src/run_metadata.rs`).** Measured by
  `tests/lane_metadata_parity.rs` on 2026-09-07, the native lanes carried none of the run-level
  metadata the mzML lane inherits from ProteoWizard: no sample, no acquisition time, no serial,
  no vendor model term, no acquisition-software version, one synthesised source-file entry
  instead of the digested members, and a generic `file_description.contents`. A shared seam now
  merges what each vendor file STATES onto the archive, field by field and idempotently, and
  every lane declares its members with MS:1000569 SHA-1s:
  - **Bruker TDF/TSF** — `GlobalMetadata` (`analysis.tdf`/`analysis.tsf`, read-only): timsTOF
    family term MS:1003123, `InstrumentName` as the MS:1000031 value, serial, TOF analyzer,
    `AcquisitionSoftware` + version (MS:1000692), `SampleName`, the zoned
    `AcquisitionDateTime`; members `analysis.tdf` + `analysis.tdf_bin` (MS:1002817/MS:1002818) or
    `.tsf` + `.tsf_bin` (MS:1003282/MS:1003283). A 0-byte `analysis.tsf` beside a real `.tdf`
    (PXD076703) no longer wins the lookup.
  - **Agilent `.d`** (`src/agilent_meta.rs`, any host) — `AcqData/Devices.xml` (MS:1000490,
    model name, model number, serial, the analyzers the device type implies), `Contents.xml`
    (`AcquiredTime` WITH its stated UTC offset, MassHunter MS:1000678 + `AcqSoftwareVersion`),
    `sample_info.xml` (sample name); members = the AcqData files ProteoWizard lists, minus
    exported text formats and dot/AppleDouble names.
  - **Waters `.raw`** (`src/waters_meta.rs`, any host) — `_HEADER.TXT` (`Instrument` →
    MS:1000126 + model + serial unless `#NotSet`, `Acquired Name` + descriptors → sample,
    `Acquired Date/Time`), `_extern.inf` (`Created by` → MassLynx MS:1000534 version); members
    `_FUNCnnn.DAT` in numeric order (Waters nativeID format) then the side files.
  - **SciEX `.wiff`** (glue `RunInfo`/`RunString`, Windows) — MS:1000121 + `InstrumentName`,
    serial, Analyst MS:1000551 + `SoftwareVersion` (e.g. `SCIEX OS 3.0.0.3339`), the sample's
    name, `AcquisitionDateTime`; members `.wiff` + `.wiff.scan` (MS:1000562/MS:1000770),
    digested BEFORE Clearcore2 opens them.
  - **Shimadzu `.lcd`** — the MS:1002998 family term beside the `SystemName` value;
    `SampleInfo.AnalysisDate`.
  `file_description.contents` now states what was written (MS1/MSn spectrum, centroid/profile,
  TIC chromatogram) instead of the generic `mass spectrum` (the adapter injects MS:1000294 only
  when no data-file-content child is present).
- **Acquisition time policy.** A vendor time WITH a stated offset (Agilent `Contents.xml`,
  Bruker `GlobalMetadata`) becomes `run.start_time` verbatim. A wall clock WITHOUT a zone
  (Waters, Shimadzu, SciEX) does NOT: RFC 3339 has no "zone unknown", so `run.start_time` stays
  null and the clock is preserved verbatim in a `metadata.acquisition_time` index block
  `{wall_clock, zone: "unstated", source, note}`. ProteoWizard labels the same clock `Z`
  (Capan2) or shifts a stated one by the CONVERTING host's zone (blank1: 18:11Z for a file that
  says 13:11:27-04:00 = 17:11Z) — claims the native lane refuses to make.
- **Bruker TSF precursors.** Every MS2 frame carries its `FrameMsMsInfo` row: selected ion
  `TriggerMass` with the stated charge (unstated stays null), isolation window ±`IsolationWidth`/2
  (target only when the width is unstated), CID with the signed `CollisionEnergy`,
  `precursor_id = frame=<Parent>` so `precursor_index` resolves. 30/30 against the pwiz twin of
  the urine fixture. Pinned by `tests/run_metadata_native.rs` (set `MZPC_TSF_FIXTURE`).
- **Waters ion mobility (HDMSe / HDDDA) read natively, as frames.** The native `.raw` lane read the
  drift-SUMMED spectrum (`readScan`) and lost the drift dimension: Capan2 (Synapt G2-Si HDMSe) came
  out as 1,989 summed scans where ProteoWizard writes 397,800 per-drift-bin spectra (1,989 × 200).
  Every function whose `_funcNNN.cdt` exists and whose `getDriftScanCount` is > 0 is now read bin by
  bin (`readDriftScan`) and written as ONE spectrum per MassLynx scan — a frame — whose points are
  sorted by (m/z, drift time) and carry a per-point `raw ion mobility array` (MS:1003007, ms), the
  shape of pwiz's own `--combineIonMobilitySpectra` output and of the Bruker ims-compact lane. The
  frame states its drift-time bounds (MS:1003439/1003440), `transformations` gains `sort-by-mz`,
  and a `waters_drift` index block carries the run's bin → ms table, `mob_cal.csv` verbatim, the
  lock-mass function and the functions that were not written (below). Frames are written with the
  writer's zero-run mask OFF — in the interleaved frame a run of zeros is several bins' trace
  boundaries meeting, and the mask kept only its first and last zero — so every point MassLynx
  returns is stored, and the spectra are in acquisition-time order across functions, as pwiz orders
  them. Verified bin by bin against pwiz's per-bin spectra on Capan2 frames of every function:
  on nine frames of functions 1–3 the non-zero point multisets and intensities are identical in
  1,799/1,799 populated bins, m/z within 2.6e-7 (numpress on both sides), the drift table identical,
  frame TIC = Σ pwiz per-bin TIC, RT identical; the only difference is MassLynx's two zero-intensity
  sentinel points at the scan-window bounds (m/z 49.98 and 600.06 on Capan2) that every bin carries —
  the native lane keeps them, pwiz strips them. The frame archive is 531 MB where the per-bin twin is 965 MB and the summed archive was
  166 MB.
  **Per-scan metadata and precursors from the SDK.** Retention time (`getRetentionTime`; it was 0.0
  on every row), polarity (`getIonMode`), scan window (`getAcquisitionMassRange`), the MS level from
  the function-type CODE (`getFunctionType`, pwiz's table: MSMS / MS2 / TOFD / QUAD AUTO DAU are MS2,
  the second function of an MSe pair is MS2, every other MS function is MS1; SIR / MRM / NL / NG
  functions are chromatograms and DAD / DLY / CAT / OFF / PSD / AutoSpec ones are not spectra — both
  are skipped with a log line, and a file with no spectrum function is refused with the msconvert
  remedy), the lock-mass function (`getLockMassFunction`, else the method's REFERENCE section) and
  the **scan items** through the MassLynx parameters object (`createParameters` /
  `getScanItemsInFunction` / `getScanItemValue`): SET_MASS > 0 becomes a selected ion with a
  target-only isolation window, COLLISION_ENERGY the activation energy (beam-type CID), and an MSe
  elevated-energy scan whose set mass is 0 gets a precursor whose isolation window IS the function's
  acquisition mass range (target = midpoint, bounds = the range) with an activation parameter
  `isolation window source = acquisition mass range` and no selected ion — ProteoWizard's convention,
  adopted after establishing that nothing in the file or the DLL states any narrower window (the
  quadrupole is non-resolving in MSe; `getFunction/IndexPrecursorMassRange` and `getPrecursorMass`
  answer only for SONAR, and the DDA processor's quad-isolation-window parameters are 0/0 unless a
  `_dda.inf` sidecar supplies them). A DDA set mass keeps its target-only window: its width is not
  stated either; the tune page's quadrupole settings (`LM/HM Resolution`, `MS Profile Type`,
  `MSProfileMass/Dwell/Ramp 1..3`) travel verbatim as instrument-configuration parameters so a reader can
  bound the RF-only pass band (Capan2: 682 precursor rows on the 682 high-energy scans, where pwiz writes the same
  window on each of the 136,400 drift-bin spectra). On a Fast-DDA HDDDA run (PXD073126, ten IMS functions) the frames are identical to pwiz's bins the
  same way and 600/600 precursor rows agree with pwiz's (selected ion, target-only window, CE). The
  transfer collision-energy ramp
  comes from the method text (`_extern.inf`) as MS:1002013/1002014. `SONAR Enabled` is read per
  function: a SONAR function's bins are quadrupole positions, not drift times, so it is written as the
  drift-summed scan with a warning and `sonar: true` in the block rather than mislabelled as drift
  (`sonar_checked` is false when the file's item table has no such item — Capan2's 44-entry table). **Collapsed retention-time functions** (Capan2 functions 4–6:
  one row per drift bin whose "retention time" is the drift table — run-summed mobilograms of
  functions 1–3, which pwiz writes as 200 × 200 mostly empty spectra) are recognised structurally
  and not written as spectra (`MZPC_WATERS_KEEP_COLLAPSED=1` keeps them). The C shapes of all these
  exports differ from what pwiz's C++ wrapper suggests and were established by probing on the box
  (`src/waters.rs` header): `getDriftTime` has no function argument, `getAcquisitionMassRange` has
  a fifth, function type and ion mode come back as codes, and scan items are reachable only through
  the parameters object (the DLL's item table starts at 401).
- **Shimadzu acquisition start, sample and LabSolutions version from the `.lcd` itself
  (`src/shimadzu_meta.rs`, any host).** The file's OLE2 `File Property` stream holds
  `SampleInfo.DateTime` as a UTC FILETIME (split into `dwLow/dwHighDateTime`) beside the writing PC's
  own GMT offset (`szLocGMTDiffGenDateTime`, `+01'00'`), so the native lane now writes a fully zoned
  `run.start_time` (Blind: `2024-02-15T11:47:18.756+01:00`), the sample name/id/vial/operator/
  injection volume and `LabSolutions 5.114`. Established by a byte-level search of the file (the
  OLE2 directory FILETIMEs and the MS-CAB local stamps inside the same file agree on UTC and on the
  +1 h). The vendor DLL exposes the same instant as `SampleInfo.AnalysisDate`, which comes back empty
  in this converter's .NET 8 host; ProteoWizard reads it and then shifts it by the CONVERTING host's
  current offset (`adjustUnknownTimeZonesToHostTimeZone`), writing `08:47:18Z` — two hours early.
  The `cfb` crate is a new dependency.
- **`--sample N`** selects the sample of a multi-sample WIFF (1-based; the msconvert lane maps it
  to `--runIndexSet N-1`). A multi-sample WIFF without `--sample` is refused and lists its samples.

### Fixed

- **The writer masked zero-intensity runs on every profile spectrum of the chunked data facet,
  whatever it was built with.** `write_spectrum` passed `is_profile` where the chunk builder expects
  the `drop_zero_intensity` flag, so `mask_zero_intensity_runs = false` never reached the data facet.
  No released archive changes — every lane passed `true` and declared `zero-run-mask` — but the
  Waters frame lane, the first to turn the mask off, still lost its bins' zero flanks until this
  fix. `tests/frame_zero_runs.rs` pins it: a four-bin interleaved frame round-trips 56/56 points
  with the mask off under numpress, delta and basic chunking, and 52/56 with it on.

- **SciEX MRM/SIM dwell runs are refused by the native lane** (`En_PPY.wiff`,
  `IPX0002633001_D-239.wiff` in the corpus): it stored each dwell as a one-point spectrum without
  its transition (154,520 and 2,215 "spectra"), where msconvert writes SRM chromatograms with Q1/Q3,
  compound and collision energy. The glue classifies every experiment by type; a run whose
  experiments are all MRM/SIM dwells exits 1 naming `--via-msconvert`, and the box harness routes
  it there (`tools/box_convert_remote.ps1`). MRM-HR (scan) runs still convert natively. Unreadable
  samples are refused too, instead of being read as empty.
- **Target-only isolation windows keep NULL offsets.** An isolation window whose width the
  source does not state was written with lower/upper offsets of ±target (measured on RS080806,
  Minimal_DDA and En_PPY). Pinned by `tests/fixtures/target_only_window.mzML`.
**Output change.** Archives of a centroid ion-mobility mzML gain the per-peak mobility column
they were missing (below); nothing else changes bytes. The corpus rebuild picks them up.
- **The mzML lane silently dropped the per-peak ion-mobility array of a CENTROID IMS spectrum.**
  mzdata's mzML reader builds a `CentroidPeak` set eagerly for every centroid spectrum, and the
  vendored writer followed `peaks()` for both the peak-facet schema
  (`ArrayTypesSampler::visit_spectrum`) and the peak rows (`write_spectrum_data`). That set holds
  only m/z + intensity, so an MS:1003006 `mean inverse reduced ion mobility array` (pwiz
  `--combineIonMobilitySpectra` output — or any other per-peak array, a charge array included)
  left behind in `raw_arrays()` reached neither a column nor `auxiliary_arrays`:
  `spectrum_array_index` listed m/z + intensity and `number_of_auxiliary_arrays` was 0 on every
  `*-combineIMS-*centroid` archive of the pwiz Bruker corpus. A centroid spectrum whose raw
  arrays carry more than its peak set is now routed — schema and rows — through its raw arrays
  (`centroid_arrays_beyond_peaks`, `vendor/mzpeak_prototyping/src/writer/base.rs`), so the
  mobility lands as `chunk.mean_inverse_reduced_ion_mobility` (chunked layout) or
  `point.mean_inverse_reduced_ion_mobility` (point layout) and reads back bit-identical. A
  spectrum with nothing beyond m/z + intensity keeps the peak-set path and its schema unchanged.
  A second hole on the same path is closed with it: `ChunkBuffers::add_raw_chunked` and
  `add_raw_mz_boundary` discarded the chunker's auxiliary arrays, so an array absent from the
  chunk schema was dropped instead of spilled to `auxiliary_arrays`; they are now handed up.
  Pinned by `tests/ims_centroid_mobility_array.rs` over the new
  `tests/data/pasef_combineims_centroid.pwiz.mzML` (pwiz `Reader_Bruker_Test.data`, PASEF frame 6
  combined over its 100 scans, 1391 peaks), in both layouts.

- **pwiz Waters MSe archives carried `isolation_window_lower_offset = 0`.** mzdata 0.66.6's mzML
  reader keeps only the FIRST isolation-window offset when both offsets precede the target m/z (the
  second falls into a `_ => {}` arm while the window is in its `Offset` state), and ProteoWizard's
  Waters writer emits exactly that order — upper offset, lower offset, target
  (`SpectrumList_Waters.cpp:308-316`). Every precursor of the Capan2 pwiz twin (136,400/136,400)
  read `{target 325, lower 0, upper 275}` for a window pwiz declares as 325 ± 275 (50..600). Fixed
  in the reader on our mzdata fork, pinned through `[patch.crates-io]` at the same 0.66.6
  (`Cargo.toml`), and sent upstream as
  [mobiusklein/mzdata#58](https://github.com/mobiusklein/mzdata/pull/58) — drop the patch and bump
  the pin once a release carries it. Pinned by `tests/isolation_window_offset_order.rs` on a fixture
  that lists the offsets in both orders. Any mzML-lane archive whose source lists the offsets before
  the target (all pwiz Waters MSe/HDMSe twins) is not current and needs a rebuild; the native Waters
  lane is unaffected (it builds its precursors itself: set mass, acquisition-range MSe window).

### Changed

- **Empty spectra stay.** The SciEX native lane writes every acquired spectrum, including the
  zero-point ones ProteoWizard drops (SWATH: 11,583 of 148,571; a scheduled MRM-HR run: 16,790 of
  23,646). Measured cost after re-encoding the metadata facets without them: 0.007–0.012 % of the
  SWATH archive and 0.2–0.6 % of the MRM-HR archive — an empty row compresses to ~7–20 B. Keeping
  them preserves the cycle structure; nothing changes here.
- `tests/lane_metadata_parity.rs` compares VALUES, not just presence: `run.start_time` as an
  instant, serial and model strings, per-member digests, `id@version` software, sample names,
  the contents set and the `acquisition_time` wall clock; a rule that no longer fires is an error.
## [0.11.2] — 2026-09-07

**Output change.** The footer count keys of the data facets change meaning (below) — every
`spectra_data`, every `spectra_peaks` with zero-peak spectra, and every `chromatograms_data` and
`wavelength_spectra_data` (new keys) — so archives written by 0.11.1 are not current: the corpus
is rebuilt once with this release, as usual. Parquet data bytes do not change.

### Fixed

- **Data-facet footer counts describe THIS file, not the run — and an empty `spectra_data`
  says 0 (issue #1, pjones).** The vendored writer stamped the archive-wide spectrum ordinal as
  `spectrum_count` on `spectra_data` and every metadata facet (and on `spectra_peaks` the number
  of centroid spectra handed to it, zero-peak spectra included), and on `spectra_data` a
  `spectrum_data_point_count` that was the SUM of both data facets' points. A centroid-only run therefore shipped an empty
  `spectra_data.parquet` declaring every spectrum and every peak of `spectra_peaks` (84 of the 201
  published archives; thermo-orbitrap-astral declared 307,590 on 0 rows), a mixed profile/centroid
  run over-declared its non-empty `spectra_data` (at least 22 archives — the largest facets were
  not scanned; PXD076001 declared 255,623 where 2,521 spectra have rows), and a reader that plans from the footer — the issue's C++ dumper —
  queried hundreds of thousands of spectra that were not there. The definition now: on a DATA facet
  (`spectra_data`, `spectra_peaks`, `chromatograms_data`), `<entity>_count` is the number of
  entities with at least one row in this file — a cardinality, never an index bound (facet indices
  are sparse), never the run total — and `<entity>_data_point_count` is the points in this file.
  The run total stays on the primary metadata facet (`spectra_metadata`, `chromatograms_metadata`).
  Implemented as an `entry_count` beside `point_count` in the data-facet buffers
  (`vendor/mzpeak_prototyping/src/writer/array_buffer.rs`), counted where rows are stored, so every
  write path (peak lists, raw arrays, chunked, ims-chunked, TOF-grid) is covered; `spectra_peaks`
  now counts spectra WITH rows rather than spectra handed to it (a zero-peak spectrum is not an
  entry — at least 18 corpus archives were off by exactly their zero-peak spectra).
  `chromatograms_data` gains `chromatogram_count` and `wavelength_spectra_data` gains
  `wavelength_spectrum_count` under the same definition. The metadata secondaries
  (`_scans`, `_precursors`, `_selected_ions`) keep the run total: no count of theirs is "the"
  count, and nothing reads it. The archive rewrite path (`src/filter.rs`) already used this
  definition on data facets. Pinned by `tests/footer_counts.rs` over `tiny.pwiz.1.1.mzML` (1/10
  profile, 2/30 peaks with the empty spectrum excluded, run total 4) and the new
  `tests/fixtures/tiny_centroid_only.mzML` (0/0 on `spectra_data`) and the PDA-UV
  `tests/fixtures/pda_uv.pwiz.mzML` (8/8 on the wavelength facets). Data bytes are untouched: the
  Parquet bodies of the fixture archives are byte-identical to their 0.11.1 builds, only the
  footers differ. The keys are not defined by the specification; the definition above is to be
  proposed to HUPO-PSI (draft in the analysis directory), together with an issue against the
  upstream python reader, which uses `spectrum_count` as its default iteration bound and already
  reads 0 of 52 spectra from an `--rt`-filtered archive — it needs to prefer its row-group-max
  fallback.
- **`wavelength_spectra_metadata_scans` declared `wavelength_spectrum_count = 0` on a populated
  table.** The count was read from the metadata builder AFTER `finish_spectrum()` had drained it;
  the published PDA-UV archive shows 8 rows / 0. Taken from the builder's ordinal counter now,
  before the drain.

### Added

- **`tests/lane_metadata_parity.rs` — does the native lane carry the same metadata as the mzML
  lane?** Given pairs of archives built from the SAME source by both lanes, it extracts a
  normalised metadata surface from each (index blocks, run block, source files and checksums,
  instrument configurations, software, the column set and population of every metadata facet, the
  chromatogram inventory, the categorical histograms), diffs them, and classifies every difference
  as `ByDesign` (the lanes legitimately differ — layout, codec blocks, or the native lane carrying
  MORE, such as its MZP grid coefficients) or `Defect` (metadata the native lane could carry and
  does not). Anything matching neither fails the test, so a new loss cannot land unnoticed; the
  `EXPECTED` table is the written record of the known ones. `tools/lane_pairs.ps1` builds the pairs
  on the Windows box from its raw cache, since the native lanes exist nowhere else; without
  `MZPC_LANE_PAIRS` the test skips like the other corpus-gated tests.
- First run over four pairs — Shimadzu `.lcd`, Agilent 5977B GC-MS `.d`, and two SciEX `.wiff`:
  83/12/7, 83/6/11, 39/12/51 and 40/12/50 facts identical / by design / tracked losses. The two
  SciEX units are MRM acquisitions, where the lanes disagree about what the data ARE — see
  `BACKLOG.md`.

## [0.11.1] — 2026-09-07

### Fixed

- **The by-design refusal introduced in 0.11.0 skipped the msconvert fallback it was supposed to
  label.** `tools/box_convert_remote.ps1` gained an `elseif` that recognised a refused Agilent unit
  (MRM/SIM dwell data, IM-QTOF) and set `path=refused->msconvert` so `box_convert.sh` would not
  raise its native-failure alarm — but that branch sat ahead of the `else` that actually runs
  msconvert, so it intercepted exactly the units that need the fallback. The native non-zero exit
  survived, no archive was written, the upload gate rejected the job, and the driver reported
  CONV-FAIL one line after announcing that the msconvert archive was the intended output. The three
  refused corpus units (PC_Allan1, MTBLS243, FM_01_Pos) would have hard-failed the next rebuild —
  which 0.11.0 forces, since every `.built` stamp reads 0.10.2 and `OUTPUT_COMPATIBLE` groups only
  0.7.6–0.7.8. Nothing could have been lost (the box publishes only on verified success), but the
  units would have frozen at 0.10.2 and the run would have reported failures. Classification and
  fallback are now separate: the branch chooses the note, then every non-zero exit falls through to
  the conversion, with the ramdisk free-space guard covering the refusal route too (FM_01_Pos is a
  1.2 GB `.d` that always takes it). The classifier also collapses whitespace before matching,
  because PowerShell wraps native stderr under `*>` and a line-wise match can miss a split phrase;
  a misclassification now costs only the wording of a warning, never an archive.

## [0.11.0] — 2026-09-06

The Agilent native lane, restored (owner decision 2026-09-04, option A, time-boxed and gated on a
real conversion), plus the Windows-only dead-code sweep the same decision bundled with it.

### Added

- **Native Agilent `.d` (MHDAC) conversion on Windows.** `src/agilent.rs` is the subprocess reader
  from cc8245e (2026-06-27) that merge 5a62b90 dropped: it spawns the net48 `AgilentGlueHost.exe`
  (`glue/agilent`, unchanged design) once per `.d` and reads the host's binary output back
  through a new host-testable parser, `src/agl.rs` (3 unit tests that run on every OS, the same
  pattern as `pwiz_layout`). Two adaptations from cc8245e: the MHDAC directory comes from
  `pwiz_layout::agilent_dll_dir` (both ProteoWizard layouts), and no blanket `MS:1000294` is
  attached. Verified on the box against the msconvert lane: a 5977B GC-MS run (MTBLS11742
  blank1.D, 7,017 scans) is identical spectrum for spectrum — same 83,850 points, per-spectrum
  TIC equal to the last digit, RT to 1e-13 min; a 6545 Q-TOF profile run (agilent-qtof S25,
  242 MB, 1,502 scans, 181,196,503 points) converts in 20 s with the same points and RT and,
  on the spectrum compared point by point, intensities equal to the last digit (m/z within
  1.07 ppm of the msconvert+`--tof-grid` build, which is that build's own quantization).
- **Protocol `AGL2`.** The host now writes MHDAC's `ScanTypes` and the instrument identity
  (device type, device name, serial) ahead of the offset table; the converter refuses an `AGL1`
  file with "rebuild glue/agilent" instead of guessing where the table starts.
- ⚠️ **MRM/SIM-only runs are refused by the native lane** and pointed at `--via-msconvert`.
  MHDAC presents a 6490 dMRM `.d` as one one-point "MS2 spectrum" per dwell — 27,674 of them for
  MTBLS243, 11,728 for PC_Allan1 — while the data are the 113 / 201 SRM transition chromatograms
  the msconvert lane writes; the guard (`agl::is_dwell_only`) keys on MHDAC's scan-type names, so
  a run with any scan type keeps its scans and the corpus harness falls back to msconvert for the
  dwell-only ones — verified on the box: both 6490 units exit 1 with the message and no output,
  the GC-MS and Q-TOF runs report `Scan` and convert. The instrument model is recorded from MHDAC's
  device type and name (`QTOF (QuadrupoleTimeOfFlight)`, `SingleQuadrupole`); the serial number is
  not yet (the msconvert lane has it — the MHDAC member is still to be found, backlog).

### Changed

- ⚠️ **IM-QTOF runs are refused by the native lane too.** `AcqData/IMSFrame.bin` non-empty means a
  6560 drift-tube run; the MIDAC lane that would carry the drift dimension is still the in-process
  scaffold MHDAC-family DLLs cannot run under, so the converter refuses rather than flattening the
  run through MHDAC. The corpus unit MSV000090203 FM_01_Pos.d is such a run (it was misremembered
  as Bruker); it stays on msconvert.
- **Safety and diagnostics around the host** (review findings, all landed): the `.part` file a
  natively crashed host leaves is removed with the `.bin`; `MZPC_AGILENT_TMPDIR` places the
  materialised run on disk when `TEMP` points at a RAM disk (the box scripts set it); a missing
  `MassSpecDataReader.dll` is reported before the spawn, naming `MZPC_PWIZ_DIR`; a successful
  host's stderr is logged at warn level (it now reports how many NaN/Inf intensities it stored as
  0); a scan whose retention time MHDAC could not supply is written as NaN by the host and stored
  as 0.0 with one counted warning (0.0 used to be both the value and the sentinel); a mixed
  Scan+MRM method warns that its dwells are stored as one-point spectra; `--tof-grid` on this
  lane warns that it is not applied; inspecting an Agilent `.d` never fails the run (it prints the
  scan types and instrument, or the refusal as a note); the box scripts mark a refusal as
  `path=refused->msconvert` so it does not trip the native-failure alarm. The Shimadzu
  centroid-rotation warning, once raised by the removed `sample_arrays()` before the writer
  opened, is now raised at the first centroid fetch — same warning, later.
- **Pins and CI.** `agl::glue_writes_what_this_parser_reads` pins the C# writer's magic, string
  order and record layout against the Rust parser on every host (the Shimadzu-style source pin,
  before drift can ship); the Windows workflow boots the built `AgilentGlueHost.exe` and expects
  its usage exit, the only MHDAC-free execution available.
- ⚠️ **Corpus routing.** Under the native-first box policy the Q-TOF unit `agilent-qtof/…S25` will
  convert natively on the next rerun (f64 m/z, numpress-chunked by default: 245 MB against the
  200 MB msconvert+`--tof-grid` build; `--tof-grid` on this lane is a backlog item), the two
  6490 dMRM units stay on msconvert via the refusal, the 5977B GC-MS unit converts natively with
  identical spectra.
- **Windows-only dead code swept** (the seven items the 0.10.0 `cfg_attr` change surfaced, plus
  what the restore made unused): the ignored `sample` parameter of the shared vendor writer and
  every reader's `sample_arrays()` (probes supply the schema since 0.9.x), `library_path`
  (BAF, timsdata), `calibration_used` (BAF), `is_empty` on five readers, Shimadzu's unread
  `spectrum_meta` v1 pointer (the export is still resolved by name), `analysis_date` (never
  recorded — a naive local time) and `lcd_path()`. The Windows build is warning-free apart from
  the vendored reader's one.
- The stale net8 `glue/agilent/AgilentGlue.runtimeconfig.json` is deleted;
  `tools/box_local_convert.ps1` points at the same ProteoWizard 3.0.26175 as the remote script;
  README, `docs/PLATFORM_SUPPORT.md`, `docs/USER_MANUAL.md`, `glue/agilent/README.md` and
  `BACKLOG.md` say the lane is wired, what it refuses, and what it costs (the host materialises
  the run at 16 B/point, ~3 GB for the 242 MB Q-TOF `.d`, removed on close).

## [0.10.2] — 2026-09-06

### Fixed

- ⚠️ **`run.default_instrument_id` is an integer again.** 0.10.0 wrote `null` for a run without an
  instrument record, calling the previous `0` a dangling reference. The specification's run block
  requires the field as an integer (`schema/ms_run.json`), so the first corpus rebuild under the
  0.10.x line produced three archives the validator refuses (`index_schema_valid`,
  `meta_run_valid`: "None is not of type 'integer'"): an LA-ESI imzML, a timsTOF `.d` without an
  instrument record, and a Bruker impact II `.d`. The normaliser now inserts one EMPTY instrument
  configuration `0` when the list is empty and points the run at it — what mzML does for an
  unknown instrument — so the reference resolves and the schema holds. The 0.10.0 changelog entry
  and manual §7 sentence that announced the `null` are superseded by this one. Found by the
  validator on the 0.10.1 corpus rerun, which was stopped and restarts under this tag.

## [0.10.1] — 2026-09-06

The two archive-content items the owner sequenced first after 0.10.0 (review ledger M6 and the
speXtract handoff's F5), sharing one corpus rebuild. ⚠️ marks an entry that changes what an archive
contains; the fix is verified on macOS (host suite green) and on the Windows box.

### Changed

- ⚠️ **TOF-grid lanes file each spectrum by the representation its source declares (M6).** The
  integer `tof_index` axis is now declared on BOTH facets — `spectra_data` (point layout) for
  profile spectra and `spectra_peaks` for centroid ones, each beside an f64 `mz` that is NULL on
  gridded rows — through one shared field definition (`tof_index_field`) and one peaks schema
  (`tof_index_peak_schema`, now carrying the f64 fallback like the `mz-grid` lattice facet). No
  route rewrites `signal_continuity` any more: the four forcing assignments (mzML `--tof-grid`
  gridded → centroid and off-grid → profile, native SCIEX gridded → centroid and off-grid →
  profile) and the Agilent `--agilent-grid` lane's blanket centroid are gone; the Agilent lane
  states Profile, which is what `MSProfile.bin` holds, and writes to `spectra_data`. Consequences
  in the archive: `spectrum_representation`, `number_of_data_points` and `number_of_peaks` mean
  what the source said (a gridded profile row now carries `MS:1000128` and `number_of_data_points`
  where it carried `MS:1000127` and `number_of_peaks`), and a reader tells a gridded row from an
  f64 one by which column is non-null, never by facet. Verified: the pwiz ABI 7600 ZenoTOF profile
  example (21 spectra, all gridded at 3.9 ppm) round-trips through `-o x.mzML` with every intensity
  identical and every m/z within the declared 5 ppm, its 118,835 points all in `spectra_data`; the
  ABI SWATH centroid example (201 spectra) stays in `spectra_peaks` with `number_of_peaks`; the
  validator passes both; the viewer reads both facets (new golden fixtures + test in mzPeakViewer,
  the first to exercise the run-wide `sciex_sqrt` grid on the profile facet). The 13 published
  TOF-grid archives (1.6 M spectra, 50 % of the corpus) carried the wrong label and are rebuilt.
- ⚠️ **Native SCIEX `spectra_data` is point layout under `--tof-grid auto|on`.** The axis has no
  chunk encoder, so the facet that now holds gridded profile spectra cannot be chunked; the
  off-lattice minority is stored flat and exact instead of numpress-chunked, and `transformations`
  no longer lists `numpress-linear` for that lane. `--tof-grid off` keeps the requested chunking
  (nothing is gridded). **Size effect, measured on the 0.10.2 corpus rebuild** (this entry first
  claimed "well under 1 % of the points" — that counted chunk rows of the old facet, not points):
  the off-lattice share is 9.2 % of the points on MSV000093587 Sample002 (758 → 966 MB, +27 %),
  3.2 % on PXD011326 (1,090 → 1,218 MB, +12 %), 2.7 % on PXD053710 (+7 %), 1.6 % on MSV000090684
  (+3.5 %), 1.1 % on PXD065872 (+2.3 %) and 0.07 % on PXD071869 (+0.2 %); the f64 `mz` column
  costs 6–9.5 B per point where numpress cost ~2–3. The other seven TOF-grid archives are within
  0.3 % of their previous size. Fidelity up, size up; a chunk-capable integer axis would recover
  it and is a backlog item, owner's call.
- ⚠️ **Converter-owned per-spectrum columns are MZP terms (F5).** `tof_c0` / `tof_c1` /
  `tof_calibration_id` moved from `MS:4000900`–`MS:4000902` to `MZP:1000003`–`MZP:1000005`, and
  the timsTOF frame inputs `tdf_t1` / `tdf_t2` / `tdf_mz_calibration_id` from `MS:4000903`–
  `MS:4000905` to new `MZP:1000008`–`MZP:1000010` (`cv/mzpeak.obo`), so the `spectra_metadata`
  columns are `opt_MZP_1000003_tof_c0` … instead of squatting the PSI-owned `MS:` namespace — what
  the specification calls a column-naming artifact and asks to be converter-owned. The SCIEX,
  Agilent and Shimadzu lanes now add the `MZP` `cv_list` entry the timsTOF lanes already wrote.
  Readers were built for the move: the vendored reader binds the coefficients by name and the
  viewer by the `_tof_c0` / `_tof_c1` / `_tdf_t1` … column-name suffix, so archives of either
  generation reconstruct; `tests/contract_strings.rs` now refuses any `MS:40009xx` accession.

### Fixed

- **mzML export of a profile-facet grid archive carried a third binary array per spectrum.** The
  vendored reader rebuilds `m/z array` from the integer axis but leaves the axis in a Profile
  spectrum's raw arrays, so `mzpeak-convert ARCHIVE -o x.mzML` wrote the raw `tof_index` as a
  nameless `MS:1000786 non-standard data array` (32-bit integers) beside m/z and intensity — on
  every native Shimadzu `.lcd` archive since 0.9.3 (13,200 of 13,200 spectra of the published
  Blind run), and, after M6 moved profile grids into `spectra_data`, on every TOF-grid archive.
  A re-import then stored it as a nameless column. The export now drops the axis once m/z has
  been reconstructed (`strip_grid_axis`); it is kept only when no m/z array exists, so a failed
  reconstruction stays visible. Verified: the ZenoTOF grid archive and the Blind native archive
  export with exactly two arrays per spectrum and no `MS:1000786`.
- `docs/USER_MANUAL.md`: `--agilent-grid` said "a per-run `{c0,c1}`" (it has always written
  per-spectrum `tof_c0`/`tof_c1`/`tof_calibration_id`); §7, §8 and §9 state the facet rule, the
  accession move and the legacy column names; the verified ProteoWizard list includes 3.0.26175.

### Tests

- `tests::tof_grid_keeps_the_source_representation` (unit, both routes, centroid source);
  `contract_strings::tof_grid_files_by_representation_pinned` (the shared field + schema, the
  axis declared on the data facet of all three lanes, no lane assigns Centroid, only the Agilent
  reader states Profile); `tests/gridded_spectrum_summaries.rs` decides "gridded" by a non-null
  `tof_index` in either facet and tolerates an absent facet; `tests/tof_grid_facets.rs` synthesizes
  a profile + centroid mzML with mzdata, converts it with `--tof-grid on`, and asserts the facet of
  every spectrum, the representation and count columns, the two-array export and the round-trip
  values (self-contained, no corpus); mzPeakViewer `tof-grid.golden.test.ts` with
  `tof-grid-profile.mzpeak` / `tof-grid-centroid.mzpeak`.

## [0.10.0] — 2026-09-04

This cycle implements the verified findings of the 2026-09-04/05 two-model adversarial review
(the ledger's blocker B2, majors M2–M5, M7–M14, M19, M22–M27, M29–M34 (open: M1, M6, M15–M18, M20–M21, M28, M35–M36 — see the review ledger) and documentation items D1–D10) under the
invariant decided on 2026-09-04: **the data is preserved as much as possible, and every
transformation is declared in the archive.** ⚠️ marks an entry that changes what an archive
*contains* — a new or reworded index key, a removed CV term, a moved value — so every archive
written by ≤ 0.9.12 differs there and the published corpus needs a reconversion to carry it.
Everything under `#[cfg(windows)]` / `#[cfg(any(windows, target_os = "linux"))]` was edited on a
macOS host and is unbuilt until the next box build; expect new (non-fatal) dead-code warnings in
the vendor modules, see *Removed*.

### Fixed

- **`.mzML.gz` input never worked.** Three support tables advertised it from the first release,
  and mzdata's `open_path` refused every gzipped file outright ("Gzipped files are not supported
  with this method"). Found by the 2026-09-04 two-model review (Fable, lens Q4), verified live.
  A gzipped input is now detected by its `1f 8b` magic — not its name — and stream-decompressed to
  a temp copy before the Latin-1 transcode and param-group sanitize stages (both sniff XML bytes,
  which do not exist until the stream is inflated), so every downstream lane sees exactly what it
  would see for the plain file: the archive is facet-for-facet identical, and `source_files` and
  the SHA-1 still describe the `.gz` the user gave us. A plain file that merely *carries* a `.gz`
  name is handed to the reader under its inner name (mzdata decides "gzipped" from the extension),
  via a hardlink, nothing decompressed. Inspection without `-o` handles both too.
  `tests/gzip_mzml.rs` pins all four cases.
- ⚠️ **No lane adds the blanket `MS:1000294 mass spectrum` any more (M33).** mzdata's
  `spectrum_type()` is first-match and the mzPeak writer infers `MS:1000579` / `MS:1000580` from
  `ms_level` only when nothing shadows it — so the parent term the vendor lanes added put
  `MS:1000294` in `spectrum_type` on every row of every SCIEX / Waters / BAF / SDK / Agilent archive
  in the corpus (83,931 of 83,931 on the SWATH archive, 154,520 of 154,520 on the QTRAP one) while
  the manual documented it as the design. Removed at `src/sciex.rs:531`, `src/waters.rs:303`,
  `src/bruker_baf.rs:860`, `src/bruker_sdk.rs:333` (`make_description`, shared by the TDF and TSF
  SDK readers), `src/bruker_tsf.rs:229`, `src/agilent.rs:479`, `src/agilent_midac.rs:399`, and the
  four unconditional plus four add-if-absent sites in `src/main.rs` (see `src/main.rs:2921`),
  together with the `mass_spectrum: &Param` parameter of `tof_grid_spectrum`, `agilent_grid_spectrum`,
  `sciex_grid_spectrum` and `sciex_f64_spectrum`. mzdata's mzML writer emits 579/580 itself. Pinned
  by `tests::spectrum_type_is_the_ms_level_child_never_the_generic_parent` and an absence assertion
  on the gridded route in `tests::tof_grid_routes_per_spectrum`.
- ⚠️ **Run metadata no longer leaks the converting machine's filesystem or a dangling instrument
  reference (M2, M34).** `fixup_run_metadata` (`src/main.rs:6139`; helpers `is_filesystem_location`
  / `is_path_shaped_run_id` at `:6119` / `:6126`) reduces every `source_files[].location` that is a
  filesystem path in any spelling (`file:////Users/…`, bare path, drive letter) to the bare `file://`
  authority — non-`file` URL schemes (`https://`, `s3://`) are kept — resets a path-shaped `run.id`
  (mzdata's TDF reader copies the full `.d` path) to the input stem, and never mints
  `default_instrument_id = 0` against an empty `instrument_configuration_list`: an absent or
  non-resolving id is clamped onto an existing configuration or left `null`. `VendorHints.instrument`
  is applied BEFORE the fixup in `convert_vendor_reader` (`src/main.rs:5716`) so the Shimadzu/SDK
  instrument is what the reference resolves against. Archives of runs without an instrument record
  (Waters, SCIEX, mzML without one) now carry `default_instrument_id: null` instead of a dangling
  `0`. Not fixed (needs the vendored writer / mzdata): the per-scan `instrument_configuration_id` —
  mzdata's `ScanEvent` has no None state and defaults to 0 (carried to `BACKLOG.md`).
- ⚠️ **`ims_calibration.chunk_tof_encoding` states the real decoding rule (M5):**
  `"chunk_start + cumsum(deltas); first delta is relative to chunk_start"` (`src/main.rs:4564`).
  The old `"delta-within-chunk; first absolute; cumsum"` described a layout the writer never
  produced — anyone implementing the stated rule decoded every chunk wrongly from its first point.
  Pinned in `tests/contract_strings.rs:51`; the manual's §9 sentence says the same.
- ⚠️ **The Shimadzu profile `tof_calibration` block says `"mz_reconstruction":
  "within-vendor-rounding"` with `"max_error_da": 5e-10` instead of `"exact"`** (ledger 0.2;
  `src/main.rs:4944`). Measured: 4,890 of 5,000 gridded points rebuild off the vendor's 1e-9 lattice
  by ≤ 0.5 step (4.15e-10 Da), inside the vendor's own ±5e-10 rounding — accurate to vendor
  precision, not bit-exact. `tests/contract_strings.rs` now asserts exactly ONE `exact` site
  (Agilent file-direct) and pins the new value (`:120`).
- ⚠️ **Shimadzu isolation window is keyed on the vendor's isolation target (`AcqModeMz`)**, no
  longer on `max(target, selected ion)`, which shifted the window whenever the selected ion was
  heavier (M7): `src/shimadzu.rs:779–810`. The selected ion is only the fallback target when the
  vendor reports none, and a window with a target but no selected ion is still written (precursor
  row without selected-ion rows) rather than dropped — the vendored writer emits the precursor row
  independently of selected-ion rows (`vendor/mzpeak_prototyping/src/writer/visitor.rs:2397–2410`,
  checked before allowing empty `ions`). Unbuilt here (`cfg(windows)`); no corpus `.lcd` with
  differing `AcqModeMz` / selected ion was checked.
- **The four mzML export lanes and the mzPeak→mzPeak filter are atomic (M14).** They wrote the
  FINAL path directly, so a failure left a partial file and under `--force` had already destroyed
  the previous output. All five now write to a temp under `TmpGuard` and rename on success:
  `mzml_tmp_path` (`src/main.rs:724`; `x.mzML` → `x.mzML.tmp`, `x.mzML.gz` → `x.mzML.tmp.gz` —
  `.gz` kept LAST so the untouched `mzml_sink` still picks the gzip encoder), and `src/filter.rs:219`
  (`<out>.mzpeak.tmp` via `crate::TmpGuard`). The gzip trailer is written by dropping the writer
  before the rename. New `tests/mzml_export_atomic.rs` (4 tests).
- **Environment levers read one way (M29–M31).** One `env_flag()` helper (`src/main.rs:113`:
  unset → `None`; empty / `0` / `false` / `no` → `Some(false)`; else `Some(true)`) now serves
  `MZPC_NO_MZ_LATTICE` (`:190`), `MZPC_DUMP_IM_TABLE` / `MZPC_DUMP_AGILENT_PROFILE` (`:904`, `:912`),
  `MZPC_BYTE_PLANE_INTENSITY` (`:4326`) and `MZPC_TIMING` (`:4447`). Before, `MZPC_BYTE_PLANE_INTENSITY=`
  (empty) silently switched the ims-compact intensity column to Float32, and the two dump levers
  fired on mere presence. ⚠️ `ims_calibration.intensity_dtype` (`int32` | `float32`,
  `src/main.rs:4569`) now records which intensity column an ims-compact archive holds, so the
  `MZPC_BYTE_PLANE_INTENSITY=0` opt-out is declared in the archive. `tests::env_flag_is_three_way`.
- **The diagnostic levers refuse to shadow a requested archive (M29, M30).** `MZPC_DUMP_IM_TABLE`,
  `MZPC_DUMP_AGILENT_PROFILE` and `MZPC_SHIMADZU_PROBE` with `--output` now exit non-zero naming the
  variable and saying no archive would be written (`refuse_diagnostic_with_output`,
  `src/main.rs:889`); they used to print and exit 0 with nothing written. `MZPC_SHIMADZU_PROBE` is
  handled in `run()` (`src/main.rs:917`; `shimadzu_probe_lever` `:1412`) instead of inside the
  Shimadzu lane — which only runs with `-o`, so the probe always swallowed the archive — a
  non-numeric or empty value is an error rather than 10, and off Windows the set lever is an error
  instead of silently ignored. `tests::dump_lever_with_output_bails_and_writes_nothing`.
- ⚠️ **A `MZPC_MAX_SPECTRA`-truncated archive is detectable offline.** Every mzPeak lane that
  honours the cap writes a `metadata.partial` index block `{partial: true, max_spectra,
  source_declared, spectra_written, cause: "MZPC_MAX_SPECTRA"}` when the cap bit (`partial_marker`,
  `src/main.rs:126`; eight sites: `convert_file`, the TOF-grid finisher, the Agilent grid, both
  ims-compact lanes, the vendor readers, native SCIEX). "No declared count and written == cap" is
  taken as truncated (an honest "maybe partial" beats a silent "complete"); a cap larger than the
  file writes no marker. The WARN stays. `tests::max_spectra_cap_writes_partial_marker`.
- **`--config` accepts the six options it promised and rejected (M12):** `representation`, `rt`,
  `ms_level`, `drop_aux`, `verbose`, `quiet` (`FileConfig`, `src/main.rs:497`; merged
  CLI-over-config-over-default in `Settings::resolve`). `--representation` is now an `Option` on the
  CLI (default `both`), and `-v` / `-q` from a config file take effect because settings resolve
  before logging is initialised (`main`, `src/main.rs:770`).
  `tests::file_config_accepts_the_six_promised_keys`.
- **`-v` / `-q` win over `RUST_LOG` (M13):** `init_logging` (`src/main.rs:867`) builds the filter
  from an explicit flag and consults `RUST_LOG` only when neither is given; the `-v` / `-q` help
  text says exactly that (it used to say the opposite of what the code did).
  `tests::explicit_verbosity_flags_win_over_rust_log`.
- **Flags dropped with exit 0 are now either honoured or refused (M10, M11).** (a) `--image` /
  `--sdrf` are threaded through the mzML TOF-grid sub-path (`convert_file_tof_grid` →
  `finish_tof_grid_archive`, `src/main.rs:2434`, `:2547`, which embeds vendor members + images +
  SDRF exactly as `finish_with_vendor_and_aux`) — the same command used to keep or lose the SDRF
  depending on whether the grid fit passed — and through `--via-msconvert` (`convert_via_msconvert`,
  `:1810`, no longer hard-codes `&[], None`). (b) A per-lane honoured-flags table (`Lane`,
  `unsupported_flags_for`, `refuse_unsupported_flags`, `src/main.rs:1214`–`:1387`) is checked in
  `run()` right after lane selection against the options the user actually passed on the command
  line (`Settings::given` — never defaults, and never a config profile's values: a profile is a
  standing default that takes effect where a lane can use it and cannot make a lane refuse; this
  holds for its `aux:` / `image:` / `sdrf:` lists too), bailing in the existing
  `--rt` / `--ms-level` style with the flag, the lane and the remedy: `.mzpeak → mzML` and `--to mzml`
  (encoder / embedding options, `--bruker-sdk`), `--agilent-grid` (images / SDRF,
  `--via-msconvert`), `--via-msconvert` (`--aux`), both `--bruker-sdk` lanes (images / SDRF,
  `--ims-chunked`, `--no-tims-recalibration`), native ims-compact and the native vendor readers
  (images / SDRF). The `.mzpeak → .mzpeak` filter lane only WARNS about its listed convert-only
  options (the dead `--zstd-level` included): it re-packs members verbatim, so an inert flag there
  loses nothing. Options a lane merely has no use for but that cannot change its output are
  deliberately not refused, so shared recipes keep working — the corpus descriptors and
  `tools/convert_vendor_ci.sh` were checked and none is refused. The `--representation` inert-flag
  warning now knows BAF honours it for mzPeak output (`representation_is_honoured`,
  `src/main.rs:852`). `tests::unsupported_flags_are_checked_against_given_only`,
  `tests::unsupported_flag_combination_is_refused_by_the_binary`, `tests::tof_grid_subpath_embeds_sdrf`.
- **`--tof-grid` reaches native SCIEX `.wiff` (M3 — the first application of the invariant).** The
  resolved mode is an `Option<TofGridMode>` (`Settings::tof_grid`) threaded through `convert_file`
  to `convert_sciex` (`src/main.rs:5238`): not given → `auto` (unchanged output), `off` → exact f64
  m/z for every spectrum via `sciex_f64_spectrum` with no `tof_calibration` block (nothing
  transformed — the opt-out the invariant requires; the published MSV000095995 archive records a
  4.986 ppm grid with no way to have switched it off), `on` → the run-wide clock fit is required.
  The mzML lane maps not-given → `off` as before. Help text updated. Unbuilt here (`cfg(windows)`).
- **`DOTNET_ROLL_FORWARD=LatestMajor` is set for Thermo `.raw` input only (M8;
  `src/main.rs:785`).** Set for every input it overrode the Shimadzu glue's own `rollForward:
  LatestMinor`, which on a .NET 9 host hoists the glue onto a runtime without the `BinaryFormatter`
  path it needs. The Shimadzu-on-.NET-9 scenario itself was not reproducible (the box has .NET 8).
- **The Shimadzu lattice-guard warning quotes the guard's tolerance from `mz_lattice::LATTICE_TOL`
  (1e-6)** instead of a hardcoded `1e-3` (`src/main.rs:5710`).
- **`mzml_output_preserves_srm_chromatograms` (`src/main.rs:7303`) is pinned to
  `general-ms/sciex-qtrap-6500/En_PPY.mzpeak`**, checks both the mzPeak→mzML and the mzML→mzML lane,
  and FAILS when the file is missing or carries no chromatograms (M27); it used to pick any
  `*MRM*.mzML` and return quietly. Still `#[ignore]` (corpus); run explicitly it passes in ~30 s.
  It drives the binary with `MZPC_MAX_SPECTRA=2000` because a full in-process pass over the
  154,520-spectrum archive through `filter_mzpeak_to_mzml` ran > 3 minutes without writing a byte
  (`MzPeakReader` per-index access: parquet page decode + `skip_records` per spectrum) — a
  performance finding for `BACKLOG.md`, not touched here. Chromatograms are carried whole regardless
  of the cap.

### Changed

- `run()` takes the resolved settings (`fn run(cli: &Cli, cfg: &Settings)`, `src/main.rs:901`);
  `Settings::resolve` runs in `main()` before `init_logging`; `convert_file`'s `tof_grid` parameter
  is `Option<TofGridMode>`.
- `tests/gridded_spectrum_summaries.rs:82` — "gridded" is keyed on FACET MEMBERSHIP (the
  `spectrum_index` appears in `spectra_peaks.parquet`, not `spectra_data.parquet`) instead of
  `number_of_peaks` being non-null, so the assertion survives the M6 fix (carrying
  `spectrum_representation` through unchanged instead of forcing centroid to steer the facet). The
  helper locates the row struct by its `spectrum_index` child so it reads both the grid lane's
  `point` and the f64 lane's `chunk` layout, and asserts no spectrum sits in both facets.
- `tools/box_convert_remote.ps1:103`: one-line note that ProteoWizard 3.0.26175 (same
  Shimadzu.LabSolutions.IO 5.0.0.0) is installed beside the pinned 3.0.26151; the pin is unchanged.

### Added

- ⚠️ **Every mzPeak lane writes a `metadata.transformations` index block** (the second half of
  the invariant; M9): `transformations_block` / `base_transformations` at `src/main.rs:4683` /
  `:4689`. Entries: `zero-run-mask` (every lane), `numpress-linear` (when that chunk codec is chosen
  on any facet), `sort-by-mz` (the generic lane actually re-ordered at least one spectrum —
  `src/main.rs:3664` tracks it instead of assuming), `tof-grid:<ppm>ppm` (a fitted grid replaced
  f64 m/z; mzML tof-grid and SCIEX per-spectrum lanes), `shimadzu:span-trim` (`src/main.rs:4924`,
  profile sqrt-grid route), `agilent:drop-zero-samples` (`src/main.rs:3136`, Agilent profile grid
  lane). `VendorHints` gained `transformations: Vec<String>`. Pinned in
  `tests/contract_strings.rs:164`; asserted on the tiny-fixture archive
  (`tests::transformations_block_declares_what_the_lane_applied`). Not declared, on purpose: the
  `--ims-chunked` layout's per-frame TOF sort (re-orders points across scans) — `BACKLOG.md`.
- ⚠️ **`ims_calibration.chord_source`** (M4; `src/main.rs:4529`): `"global_metadata"` on the
  native timsrust lane, `"sdk_tims_index_to_mz"` on `--bruker-sdk`, so a reader knows which of the
  two (a, b) chords — measured 4.28 ppm apart on 2485.d — an archive holds. Threaded as a parameter
  through `write_ims_compact_archive{,_parallel,_impl}`; pinned in `tests/contract_strings.rs:54`.
- **One loud, once-per-process `log::warn!`** (`std::sync::Once`) when a lane that carries no
  precursor writes an `ms_level > 1` row — "this reader does not yet extract precursors; MS2 rows
  will have none" (M32 interim measure): `src/sciex.rs:502`, `src/waters.rs:282`,
  `src/bruker_baf.rs:825`, `src/bruker_tsf.rs:202`, `src/agilent_profile.rs:265`. The message
  names the vendor API that carries the data.
- **`tests/shimadzu_abi_pin.rs`** (new, fixture-free, host-independent; M26): `include_str!`s
  `src/shimadzu.rs` and `glue/shimadzu/Glue.cs` and pins the Shimadzu C ABI across the language
  boundary — `REQUIRED_ABI_VERSION` (`src/shimadzu.rs:119`) equals `ShimadzuAbiVersion() => N`
  (`glue/shimadzu/Glue.cs:865`); the ordered fields and counts of `ShimadzuSpectrumMeta` /
  `ShimadzuSpectrumMetaV2` match their C# twins and V2 starts with V1 on both sides; any
  `[StructLayout]` on a twin is plain `Sequential`; every `pdcstr!("…")` export the loader resolves
  has an `[UnmanagedCallersOnly(EntryPoint = "…")]` with the same parameter count. Failure messages
  name the drifted field/export; mutation-tested (a bumped version literal, a renamed C# field and a
  renamed Rust export each fail exactly one assertion by name). It reads the sources as text, so it
  runs on macOS although the module is `cfg(windows)`; it cannot tell whether the glue DLL was
  rebuilt — that remains the release checklist's job.
- **`tests/tdf_exact_tof_calibration.rs`** (corpus-gated) now also asserts, after building
  2485.mzpeak, `metadata.ims_calibration.lossless == "tof"`, that every MS1 row of
  `spectra_metadata` carries `total_ion_current > 0` and `base_peak_intensity > 0`, and that the
  synthesized BPC (MS:1000628) and TIC (MS:1000235) traces are bit-equal, point for point, to those
  columns (400 MS1 frames) — the archive-level pin of the 0.9.11 chromatogram fix.
- **`tests/mzml_export_atomic.rs`** (new): a failed `.mzML` / `.mzML.gz` export, a failed
  `.mzpeak` filter and a failed `.mzpeak → mzML` export leave no `.tmp` behind; a successful export
  is renamed into place. Further `src/main.rs` unit tests:
  `fixup_run_metadata_strips_paths_and_never_mints_a_dangling_instrument`,
  `index_carries_no_operator_paths` (no scratch or home directory anywhere in
  `mzpeak_index.json`; every `source_files[].location == file://`), and the A1 set listed above.
- **Harness (`tools/`, ledger M22–M23):** `tools/corpus_reconvert.py:43–47`, `:143–159`, `:361` —
  a `.raw.zip` / `.d.zip` whose directory is NOT extracted beside it is a raw unit; it maps to
  `<stem>.mzpeak`, ranks below every extracted format, and is `skipped` on the host (the converter
  reads directories, not zips) so it is deferred to the box, whose remote script already extracts
  archives. The corpus now reports 201 units / 201 archives instead of 199 with two Waters archives
  (PXD052561, PXD077098) invisible. `tools/corpus_reconvert.py:616` — the report asserts
  archives-on-disk == targets; any `.mzpeak` no recognised unit produces is printed under
  `UNACCOUNTED ON DISK` and makes the run exit 1. `tools/box_convert.sh:46–63` —
  `resolve_relay_python()` picks one boto3-capable interpreter for `s3_relay.py` at startup
  (`$MZPC_PYTHON` if set, verified, no silent fallback; else the first of `python3`,
  `python3.14/13/12`, `~/anaconda3/bin/python3`, `~/miniconda3/bin/python3`, the `mzpeak314` env,
  the repo `.venv` that can `import boto3`; otherwise exit 2 naming the fix). The bare `python3`
  previously used had no boto3 on this host, so the documented single-job invocation staged
  nothing.
- **CI (`.github/workflows/windows.yml:55–100`, ledger M25):** the Windows job builds
  `glue/shimadzu/ShimadzuGlue.csproj`, asserts `glue/shimadzu/bin/Release/net8.0/ShimadzuGlue.dll`
  and its generated `ShimadzuGlue.runtimeconfig.json` exist, and asserts that config carries
  `System.Runtime.Serialization.EnableUnsafeBinaryFormatterSerialization: true` — the switch
  without which Shimadzu.LabSolutions.IO 5.0.0.0 makes every `.lcd` unreadable while the DLL still
  builds. Unrun CI (no `pwsh` on the host); the paths and the expected value were confirmed against
  a real `dotnet build` output in a scratch copy.

### Removed

- The off-Windows `convert_shimadzu` stub (its own comment said it had no caller) and the
  corpus-only test `contract_tof_grid_calibration_keys` (could not pass on its documented input;
  superseded by `tests/gridded_spectrum_summaries.rs`).
- The unconditional `#[allow(dead_code)]` on `mod bruker_baf / bruker_sdk / agilent / agilent_midac /
  sciex / shimadzu` (`src/main.rs:26–57`) is now `#[cfg_attr(not(<the module's own cfg>),
  allow(dead_code))]` — where a module is compiled it must earn its keep. The box build may show
  new dead-code WARNINGS in those modules (not errors; no `-D warnings` anywhere).
- `src/waters.rs`: the never-read `WatersReader.is_continuum` field (the per-function
  `continuum: Vec<Option<bool>>` is what is read) — the last Windows dead-code warning.
- `src/bruker_native.rs`: the placeholder test `c2_zero_sdk_goldens_match_the_sqrt_linear_pair`,
  which read a fixture that never existed and printed "skipping" forever; the same assertion runs
  against `tests/fixtures/tdf_2485_sdk_golden.json` in `sqrt_linear_pair_matches_the_vendor_sdk_goldens`.
- `src/shimadzu_grid.rs`: the unused `pub use crate::mz_lattice::{lattice_tolerance, LATTICE_TOL}`
  re-export (`:146` now re-exports only `LatticeOutcome` and `LATTICE_SCALE`) and the three
  test-only wrappers `centroid_lattice` / `lattice_tof_index_field` / `lattice_peak_arrays`;
  `LATTICE_TRANSFORM_PARAMS` is `#[cfg(test)]` (`:154`). The 0.9.12 comment claiming
  `convert_shimadzu` "calls `crate::mz_lattice::*` directly" was false — it calls
  `lattice_peak_schema` / `mz_calibration_block` / `lattice_route`; the comment and
  `mod lattice_tests` (`:249`) now say and pin exactly that, asserting through those three
  production wrappers. The now-unused `mzdata::curie`, `Param` and `ParamDescribed` imports were
  dropped from the seven vendor files of the MS:1000294 change.
- **The superseded corpus/box harness set (ledger M24** — they inferred success from a file's
  existence, the defect class 0.9.12 fixed in the live harness): `tools/convert_corpus.sh`,
  `corpus_full.sh`, `corpus_bench.sh`, `rerun-tests.sh`, `corpus_box_convert.sh`,
  `corpus_manifest.tsv`, `box_pxd_convert.sh`, `box_url_convert.ps1`, `pxd014690_convert.ps1`,
  `tof_grid_verify_lossless.py`, `tof_grid_make_mixed_mzml.py` and `tools/flash/`. Nothing live
  referenced them; git keeps the history. `.github/workflows/windows.yml:249` names the live entry
  point (`tools/corpus_reconvert.py`); `tools/corpus_ratio_table.py:2` and
  `tools/render_ratio_table.py:2` note that the TSV producers they render are gone.
- `tools/corpus_reconvert.py`: `sync_box()` and its `box_ssh()` helper (ledger M19). `box_convert.sh`
  already runs `box_update_remote.ps1`; two updaters on every `--box` run were the stray process in
  the 32-minute 2026-09-03 hang. `run_box` now passes `BOX_CONVERTER_VERSION=v<x.y.z>` to
  `box_convert.sh` explicitly (`tools/corpus_reconvert.py:404–429`), which with the existing
  `BOX_REQUIRE_VERSION=1` gives one updater, one lock, one stamp of the version that ran. The
  matching PATH-prepend workaround for the relay interpreter is gone too.
- `.github/workflows/windows.yml:55–79`: the Windows job no longer builds or asserts `glue/waters`
  (ledger M25) — no code path in `src/` loads `WatersGlue.dll`; `src/waters.rs` drives
  `MassLynxRaw.dll` directly.

### Documentation

- **Fidelity language rewritten to the decided invariant (D10).** `README.md` and
  `docs/USER_MANUAL.md` §1 no longer call the archive "lossless" or zero-run compaction "the one
  transform that is not byte-for-byte"; §8 gains a *Fidelity* block naming the four non-bit-exact
  encodings with their bounds, the six-entry `transformations` vocabulary (which lane writes which
  entry, and the one re-order not yet declared), the `mz_reconstruction` values per lane
  (`within-vendor-rounding` + `max_error_da` for Shimadzu, `exact` for Agilent file-direct,
  `bounded-lossy` + `roundtrip_tolerance_ppm` for SCIEX), and the two other new audit keys
  (`metadata.partial`, `ims_calibration.chord_source`). §7 lists `transformations` / `partial` in
  the index and states the new provenance guarantees (`source_files[].location` is never an
  operator path, `run.id` never a path, `default_instrument_id` may be `null`).
- **`docs/USER_MANUAL.md` §4 regenerated from `mzpeak-convert --help` (D1):** all 28 options with
  the help's wording and defaults (`--to`, `--rt`, `--ms-level`, `--drop-aux`, `--image`, `--sdrf`,
  `--no-chromatograms`, `--agilent-grid`, `--tof-grid` were missing; `--zstd-level` now says 3, and
  5 on the ims-compact lanes — D7), a "refused, not dropped" paragraph with the per-lane table
  generated from `unsupported_flags_for` (including the rules that config-file values never count
  as supplied and that the filter lane warns instead of refusing), and
  three subsections for the modes that existed only in `--help`: §4.1 mzML output (`--to mzml`,
  `-o x.mzML`, `-o x.mzML.gz`, atomic temp names), §4.2 filtering an existing archive, §4.3
  embedding (`--sdrf` / `--image`) with the lane-by-lane embedded / injected / refused table and the
  imzML-only nature of an explicit `--image`.
- **§5 regenerated from `FileConfig` (M12):** all 27 keys, the six new ones marked; the example was
  run against the built binary (the full file parses — the `rt`/`ms_level` keys trigger the
  documented raw-input refusal; the convert-only subset converts). States that only `<INPUT>` and
  `--config` are command-line only, and that a config value is a standing default that never counts
  as "supplied" for the refusal table.
- **§10 reconciled with the code (D8):** all 26 `MZPC_*` names (19 in `src/`, 4 in the vendored
  writer, 2 in the Shimadzu glue, 1 comment-only `MZPC_WATERS_GLUE`), the `env_flag()` semantics
  (unset / `""` / `0` / `false` / `no`), the narrower spellings the vendored writer and the C# glue
  keep (`MZPC_SHIMADZU_COARSE_MZ` is compared to the literal `1`), that the dump/probe levers refuse
  to run with `-o`, a "recorded in the archive?" column for the output-affecting levers
  (`intensity_dtype`, `partial`, `transformations`), the `MZPC_SHIMADZU_PROBE` relocation and
  numeric-only rule, and `DOTNET_ROLL_FORWARD` as Thermo-only. §8 documents the spectrum type as
  `MS:1000579` / `MS:1000580` inferred from `ms_level` (it documented `MS:1000294`); §9's chunked-TOF
  sentence says `chunk_start + cumsum(deltas)` with the first point excluded (M5).
- **The Agilent native lane is documented as not wired (B1):** `docs/USER_MANUAL.md` §6 / §11,
  `docs/PLATFORM_SUPPORT.md` and `BACKLOG.md` #9 (✅ struck, regressed by merge 5a62b90; options A /
  B / C costed under #23, decision pending) say the same thing. `BACKLOG.md` also corrects the
  `tof_c0` / `tof_c1` accession (`MS:4000900` / `MS:4000901`, not `MZP:`), marks #17–#21 as shipped,
  notes the byte-plane lever as shipped, and points at the review ledger as the current issue list.
  `README.md` badges: Rust 1.88+ (was 1.87, could obstruct a build) and the live GitHub release
  badge (was hard-coded v0.3.1) (D5). `src/bruker_baf.rs:20–22` names the real gate
  (`#[cfg(any(windows, target_os = "linux"))]`), not a non-existent `bruker_sdk` cargo feature.

## [0.9.12] — 2026-09-04

No converter behaviour change: no change to any spectrum, chromatogram or
index value against 0.9.11; the recorded converter version differs (the binary
writes `CARGO_PKG_VERSION` into every archive's processing metadata, so the
bytes are not identical — an earlier wording of this entry claimed they were).
This release carries the conversion HARNESS and two build-warning corrections.

### Fixed

- **The box pipeline could report a corpus fully converted while converting
  nothing.** Four independent defects in `tools/`. The ssh watchdog inherited
  its caller's stdout, so inside a command substitution the orphaned `sleep`
  held the pipe open and every invocation blocked for the full 7200 s timeout
  even though ssh had returned in seconds. A busy build lock aborted the entire
  run with exit 3 instead of retrying. Archives were stamped on EXISTENCE rather
  than on having changed — and because S3-first leaves the local copy stale by
  design, that labelled August archives as freshly built after the box had
  aborted without converting anything, then reported `199/199 (100.0%)`. Stale
  update locks expired after two hours rather than thirty minutes, so a host
  killed mid-update blocked every later run.
- **Two false `never used` warnings on Windows, silenced with the reason rather
  than a deletion.** `shimadzu_grid`'s four lattice wrappers bind the shared
  lattice to Shimadzu's 1e-9 `MassHigh` scale; `mod lattice_tests` exists to pin
  exactly that, and `cargo build` does not compile tests — so deleting them
  deletes the thing under test. `convert_sciex_grid`'s `vendor` parameter is
  genuinely unused and correctly so: `vendor::embed_into_archive` walks a
  DIRECTORY and a SCIEX input is a `.wiff` FILE.

## [0.9.11] — 2026-09-03

### Fixed

- **The synthesized BASE-PEAK chromatogram was dead on every grid lane.** `Ms1Chroms::observe`
  called `peaks.base_peak()`, which resolves through mzdata's m/z-keyed summary and folds to
  `(0, 0)` when the spectrum has no m/z array — precisely the case on the `tof_index` / `tof`
  lanes. Measured on published corpus archives: timsTOF `…_2485.mzpeak` BPC max **0** across all
  400 points; SciEX `Sample002.mzpeak` zero on **2,371 of 2,372**. The TIC was unaffected because
  summing intensities never needed m/z. This is the same defect class as the metadata fix in
  `bc8497c`, one facet over. `observe` now goes through a single `chromatogram_summary`, which
  calls exactly what the writer's `raw_summaries` calls (so on every ordinary lane the chromatogram
  point is BIT-EQUAL to the `total_ion_current` / `base_peak_intensity` column of the same
  spectrum — verified on `waters-xevo-g2s-qtof/QC01`, 2,281 of 2,281 MS1 rows, max diff 0.0) and
  folds the intensities directly only where mzdata cannot answer.
  **Published grid-lane archives carry a zero BPC and are worth reconverting** — measured across the
  201-archive corpus, 12 carry a genuinely dead BPC beside a healthy TIC (the grid / `ims-compact`
  set; a further 5 all-zero hits are empty single-spectrum pwiz test files, and 59 archives have no
  BPC chromatogram at all, which is expected for MS2-only and imzML inputs).
  ⚠️ **Value-moving on dual-facet archives too.** Where a spectrum carries BOTH raw arrays and a
  centroid peak list — a Shimadzu `.lcd` under `--representation both` — the synthesized TIC/BPC now
  state the PROFILE trace, because that is what the writer's own `raw_summaries` picks and the
  chromatogram must agree with the metadata column beside it. Previously the two disagreed:
  `Blind_P1_pos_012` spectrum 0 shipped column TIC 13,220 / base 834 next to chromatogram TIC
  12,877 / BPC 2,844. Those chromatogram values change on reconversion; they were never consistent
  with their own archive.
- **Agilent profile spectra were all hardcoded to negative polarity.** `src/main.rs` set
  `descr.polarity = ScanPolarity::Negative` unconditionally, with a comment admitting it was
  because one dataset happened to be negative-mode. Polarity now comes from the scan record's own
  `IonPolarity` field (resolved in the `ScanRecordType` offset walk). Only the two unambiguous
  codes become a polarity — `Unassigned` (2), `Mixed` (3), an unknown code and a schema without the
  optional element all stay `Unknown`, which the writer stores as NULL. Both profile-bearing corpus
  files are positive-mode, so the old hardcode was wrong for 100% of the profile data we hold.
- **`glue/shimadzu/ShimadzuGlue.runtimeconfig.json` could not load the vendor library.** The
  committed hand-maintained config lacked the
  `System.Runtime.Serialization.EnableUnsafeBinaryFormatterSerialization` property that the csproj
  sets, and `Shimadzu.LabSolutions.IO` 5.0.0.0 deserializes part of the `.lcd` through
  `BinaryFormatter` — so on the documented DLL-only deployment `LoadData` threw
  `NotSupportedException` and **every** `.lcd` looked unreadable. The property is now in the
  committed file (verified a strict superset of a fresh `dotnet build` output), with a
  keep-in-sync note on both sides.
- **`glue/shimadzu/Glue.cs` multiplied by a reciprocal where the vendor divides by a scale.**
  `HighMassMul = MassMultiplier / R` then `mz = MassHigh * HighMassMul` is two roundings deep and
  disagrees with the exact form on ~40 % of lattice values. Every integer→m/z site now divides by
  the integer scale it is given: `MassUnit` replaces `MassMultiplier`, `HighMassDivisor =
  MassUnit * R` (both exact integers, product ≤ 1e13, so exact in `double`) replaces `HighMassMul`,
  and `PrecursorMzUnit` / `MillisecondsPerSecond` replace their `1/x` constants. The Int64 m/z
  lattice re-rounds and was unaffected; `--no-mz-lattice`, precursor m/z and mass ranges carried the
  inexact value.
- **`tof_calibration` blocks did not say whether reconstructed m/z is exact, and one said nothing
  at all.** A reader could not tell a lane that rebuilds m/z exactly from one that accepts anything
  within `MZPC_TOF_GRID_PPM`: on `MSV000095995` the source and reconstructed base-peak m/z differ
  by 4.6 ppm. All **four** `codec: "tof-grid"` models now emit the same key set — `lossless` names
  the exactly-stored integer column (the spec's key, unchanged), and a new `mz_reconstruction` says
  `"exact"` (Agilent file-direct, Shimadzu profile) or `"bounded-lossy"` + `roundtrip_tolerance_ppm`
  (both SCIEX lanes). The fourth block, the Shimadzu profile lane, previously emitted NEITHER key
  while sharing its `model` string with the per-spectrum SCIEX lane, so a reader keying off the
  model got one answer there and null here; two published archives (`HEK_PosOAD1`,
  `Blind_P1_pos_012`) carry that gap. `tests/contract_strings.rs::tof_grid_reconstruction_keys_pinned`
  now counts emission SITES rather than asserting a fixed number, which is what let the fourth hide.
  **Additive: no key changed name or meaning, so existing readers keep working.** An interim commit
  in this cycle did rename `lossless` to `integer_column`, on the reading that it asserted a
  fidelity the lane lacked; the spec defines it as "name of the exactly-preserved stored column",
  which `tof_index` genuinely is, so the rename was reverted before release. The converter's own log
  line no longer says "lossless fit accepted" either — that one WAS a false fidelity claim.
- **Gridded spectra summarized coordinates no point in the archive occupies.** `base_peak_mz`,
  `lowest_observed_mz` and `highest_observed_mz` named the SOURCE f64 m/z while the archive stores
  an integer axis a reader can only evaluate as `(c0 + c1·k)²`. Every grid route now summarizes the
  RECONSTRUCTED coordinate, so the observed-m/z bounds contain the file's own data.
  ⚠️ **Values move**: on `swath.api-sample-centroid` all 201 spectra shift (`base_peak_mz` ≤ 2.17
  ppm, `lowest_observed_mz` ≤ 3.10 ppm, `highest_observed_mz` ≤ 1.01 ppm). Intensity-derived
  columns are untouched — intensity is stored verbatim.
  `tests/gridded_spectrum_summaries.rs` asserted the opposite contract and was relaxed to the
  grid's own round-trip bound for the three m/z columns only.
- **Unequal m/z / intensity arrays were silently truncated.** `tof_grid_spectrum` walked the pair
  with `zip`, which stops at the shorter array and returns success, so a broken decode produced a
  structurally valid archive with signal missing and no diagnostic; `sciex_grid_spectrum` guarded
  it with a `debug_assert_eq!`, a no-op in the shipped release build. Both now go through
  `require_aligned_arrays`, which refuses the conversion naming the spectrum and both lengths.
- **An Agilent scan naming an undefined `CalibrationID` used an arbitrary polynomial.**
  `load_calibration` fell back to `default_rows.values().next()` — a HashMap row chosen by a
  per-process random seed, so the same input reconstructed different m/z on different runs. Now:
  exactly one defined calibration is still used for every scan (the vendor's single-calibration
  files are unaffected); more than one with the requested ID missing is an error listing the
  missing and the defined IDs. ⚠️ **A `.d` that converted at 0.9.10 with wrong m/z now fails to
  convert.** That is deliberate — it was never producing usable data — but it is a behaviour change.
- **`MZPC_MAX_SPECTRA` truncated an archive in total silence**, and suppressed the source
  completeness check while doing it. It now emits one `WARN` per run saying the archive is PARTIAL
  and that the check is disabled.
- **The Agilent profile reader dropped scan records without a trace** — empty segments, all-zero
  intensities, and a segment past EOF, which additionally **abandoned the entire rest of the run**.
  This lane never reaches `assert_source_complete` (a `.d` declares no readable spectrum count), so
  a truncated acquisition produced a short archive and exit 0. A per-cause skip tally now backs a
  "wrote N profile spectra of M scan records" line and a warning naming each cause.
- **Nothing re-checked the `.lcd` after the vendor DLL had it open.** The source SHA-1 must be taken
  BEFORE the open (the open takes a byte-range lock), and nothing looked again afterwards. A source
  fingerprint (length + mtime, in the ungated `src/embed_aux.rs`) is now compared after the reader
  is dropped, so an OLE2 commit by the vendor library is reported instead of leaving a digest that
  silently no longer describes the file. Size+mtime rather than a re-digest: an OLE2 commit moves
  both, and re-hashing would cost a second full read of a multi-GB run on every conversion.
- **The rotated-centroid warning fired on good libraries and could stay silent on bad ones.** It now
  requires the loaded `Shimadzu.LabSolutions.IO` to be a version carrying the defect (major < 5)
  AND the file to store no profile signal, checked in that order — so a current ProteoWizard never
  probes the file at all. A version we cannot read is treated as its own state: it still warns, but
  with "could not check", never with an accusation. The glue reports the version over a new
  `LibraryVersion` export, taking the HIGHER of AssemblyVersion and FileVersion so a vendor DLL that
  pins a low AssemblyVersion cannot be called stale.
- 🚨 **`ShimadzuGlue` ABI 3 → 4** (`LibraryVersion` added). **Any prebuilt `ShimadzuGlue.dll` —
  the Flash box's included — must be rebuilt from this commit** (`dotnet build -c Release` in
  `glue/shimadzu`) before the next `.lcd` conversion: a stale DLL reports ABI 3 against a binary
  needing 4 and the first open aborts on the handshake. That refusal is by design, but the rebuild
  is a required step of this upgrade, not an optional one.

### Removed

- **The Shimadzu Stage-B experiment levers.** `MZPC_SHIMADZU_FETCH`
  (`legacy|centroid-first|centroid-only|split`), `MZPC_SHIMADZU_PROFILE_DESIRED` and
  `MZPC_SHIMADZU_DUMP` existed to prove the centroid rotation belonged to the library and not to the
  file. That question is answered (3.8.4.6016 rotates; 5.0.0.0 reads the same file correctly), and
  the answer is version-specific, so re-running the matrix on a newer library teaches nothing. They
  were also live hazards: three of the four `FETCH` modes — `PROFILE_DESIRED=0` included — select the
  very configuration that returns rotated intensities, so one stray environment variable could write
  a corrupt archive from a supported build; and `MZPC_SHIMADZU_DUMP` walked the decoded spectrum
  object's public getters by reflection, the same mechanism that got `MZPC_SHIMADZU_DUMP_READER`
  removed for rewriting the `.lcd` it was reading. Their removal also lets the glue's one-entry
  spectrum memo run unconditionally (it was bypassed whenever any lever was set), and collapses
  `SpecFor`/`FetchSpectrum` into one memoised vendor call. `MZPC_SHIMADZU_PROBE` and
  `MZPC_SHIMADZU_DEBUG` stay — neither touches the vendor object outside the ordinary read path.
- **`--mz`**, which never filtered anything: it was declared "NOT YET IMPLEMENTED" and its only
  behaviour, on both the mzPeak→mzPeak and mzPeak→mzML filter lanes, was to abort the run. `--rt`,
  `--ms-level` and `--drop-aux` are unaffected.
- **`MZPC_WATERS_GLUE` from the documentation.** No code path has ever read it: the Waters lane
  loads `MassLynxRaw.dll` directly with `libloading` and takes its directory from
  `MZPC_MASSLYNX_DIR` / `MZPC_PWIZ_DIR`. `docs/USER_MANUAL.md` §10, `docs/PLATFORM_SUPPORT.md`'s
  glue table and its `dotnet build glue/waters` line told operators to build and point at a project
  the converter never loads. (The `glue/waters/` project itself is left in the tree; it is dead
  weight, but deleting it is a call for its owner.)
- Dead code with no caller anywhere in the tree: `finish_with_vendor` (superseded by
  `finish_with_vendor_and_aux`), `filter::u8_child`, `bruker_sdk::frame_mz_minmax` (a diagnostic for
  a resolved allocation bug), `agilent_profile::d_dir` (an identity function "kept for symmetry"),
  and the unread `SciexReader::wiff_path` / `BafReader::baf_file` accessors together with the fields
  behind them.

### Changed

- `#[allow(dead_code)]` on `mod shimadzu_grid`, `mod mz_lattice` and `mod waters` is now
  `#[cfg_attr(not(windows), allow(dead_code))]`, and `src/pwiz_layout.rs` / `src/embed_aux.rs` say
  per item (or once, at module scope) *why* an item has no caller on this host. A blanket allow on a
  module that compiles everywhere hides real rot; the four dead functions above were found underneath
  exactly such an allow.

### Documentation

- **Every text that still called the Shimadzu centroid defect inherent and unreachable is
  corrected** (the gap 0.9.9 recorded). The defect belongs to
  `Shimadzu.LabSolutions.IO.IoModule.dll` **3.8.4.6016**; version **5.0.0.0**, shipped by a current
  ProteoWizard (**3.0.26151** verified), reads the same profile-less `.lcd` files correctly, and
  msconvert only appeared to confirm the defect because it was driving the same old DLL out of the
  same directory. The remedy is a current ProteoWizard — **not** a LabSolutions mzML export.
  - `glue/shimadzu/README.md`: the "Known vendor defect" section is now "Stale-library defect:
    misaligned centroids from `Shimadzu.LabSolutions.IO` **3.8.4.6016**", keeping the measured 3.8.4
    evidence as history beside the 5.0.0.0 numbers, plus how to check the installed `FileVersion`,
    and why a hand-placed `ShimadzuGlue.runtimeconfig.json` must carry the
    `System.Runtime.Serialization.EnableUnsafeBinaryFormatterSerialization` property or **every**
    `.lcd` fails to load.
  - `docs/USER_MANUAL.md` §8 and §11, and `docs/PLATFORM_SUPPORT.md`: the minimum ProteoWizard
    expectation is stated where `MZPC_PWIZ_DIR` is documented, and the **FLASHApp/OpenMS third-party
    bundle is named as a known-stale source** (it carries ProteoWizard 3.0.22187, July 2022, hence
    3.8.4.6016). Both DLL layouts (`vendor_api/<Vendor>` and flat beside `msconvert.exe`) are now
    described, matching the 0.9.9 probe.
  - `REPLY-mzpeak-converter-IH2.md` (the speXtract collaborator reply) gains a dated addendum. Note
    for the record: that reply never actually carried the Shimadzu guidance the 0.9.9 "Known gaps"
    note attributed to it — it is a timsTOF document — so the addendum states the corrected
    guidance rather than retracting text that was never there.
  - Older CHANGELOG entries are left as released history with short bracketed
    *[superseded — see 0.9.9]* pointers; nothing measured has been rewritten.
- **`docs/USER_MANUAL.md` §10 now documents every `MZPC_*` variable the converter reads**, split
  into deployment, output-affecting and diagnostic groups: the table named six of the twenty-five
  it reads. The output-affecting group carries the warning that these change the written bytes without
  being recorded in the archive (`MZPC_MAX_SPECTRA` in particular truncates AND disables the
  completeness check, so a partial archive exits 0), and points at the equivalent CLI flag where one
  exists.
- **`docs/mzpeakviewer-compliance-reply.md` told readers to reconstruct lattice m/z the wrong way
  round.** Its 2026-09-02 addendum said the viewer should multiply by `mzpeak:transform_params`
  (`1/scale`) and called `tof_index / scale` "1 ulp off on ~40 % of lattice values" — the exact
  inverse of the contract v0.9.8 shipped, where the DIVISION is normative and the reference reader
  was fixed to divide. The stale paragraph now carries an inline reversal marker and a dated
  addendum states the normative rule (recover the integer scale, divide; multiply only for a
  transform that is not an exact reciprocal). `glue/shimadzu/README.md`'s reconstruct column said
  `1e-9 · tof_index` and now says `tof_index / 1e9`, matching `docs/USER_MANUAL.md` §9, which was
  already correct.
- **Three in-code comments asserted behaviour the code does not have.** `src/shimadzu.rs` claimed
  the `--representation profile` fallback "hits the A5 gate and hard-errors" on a profile-less file
  — there is no such gate and `warn_if_rotated_centroids` deliberately only warns, as its own doc
  says two screens up. `src/shimadzu_grid.rs` and `src/main.rs` justified trimming the scan-window
  zero pad by claiming "the writer drops zero-intensity profile runs anyway"; it does not — the
  compaction keeps one boundary zero per run (the published `HEK_PosOAD1.mzpeak` stores 4.76 M
  zeros), so the route's own `signal_span` trim is the only thing keeping the pad out. `bruker_baf`'s
  `prefer_profile` field still described itself as "currently always false" after `--representation
  profile` started setting it. Also reunited a `sanitize_param_groups` doc comment that a later
  insertion had split in half, leaving `assert_source_complete_tmp` documented by a truncated
  paragraph about an unrelated mzML workaround.
- `README.md` gains the missing **Shimadzu `.lcd` (native)** row, and `docs/PLATFORM_SUPPORT.md`
  the missing **Shimadzu** row in the .NET glue table plus its `dotnet build` line.
- **Two support-matrix rows advertised lanes that open nothing.**
  - *Agilent `.d` (non-IM, native)* was ✅ on Windows "via `AgilentGlueHost.exe`". The two halves
    are different programs: `glue/agilent/Glue.cs` has no `Exports` type and zero
    `[UnmanagedCallersOnly]` attributes, its csproj builds a **net48 EXE** (so no `AgilentGlue.dll`
    and no runtimeconfig), while `src/agilent.rs` still requires both files and resolves six
    exports from `AgilentGlue.Exports` — and nothing in `src/` spawns the EXE or reads its `AGL1`
    output. Every entry point (`convert`, `--to mzml`, `inspect`) fails at open, loudly. The row is
    now ⛔ **not wired**, with the diagnosis and the revive-or-delete pointer to `BACKLOG.md`; the
    matching glue-table row and `dotnet build` line are annotated the same way.
  - *Agilent `.d` profile (`--agilent-grid`)* was ✅ on all three platforms. Neither profile-bearing
    `.d` in the corpus converts today (`LZF: back-reference before output start` on one, an IM-QTOF
    `MSScan.xsd` with no `SpectrumParamsType` on the other), so the row is ⚠️ with both gaps named.
    Consequence for the polarity fix above: it is verified at the scan-record level, not end to end.
- **`glue/waters/` is labelled ⛔ NOT WIRED** at the top of its README and in `WatersGlue.csproj`.
  Both still told operators to build it and point `MZPC_WATERS_GLUE` at it, contradicting the
  removal of that variable from the user-facing docs — and they are the files an operator working
  that lane actually opens. `src/waters.rs` loads `MassLynxRaw.dll` directly from
  `MZPC_MASSLYNX_DIR` / `MZPC_PWIZ_DIR`.
- Two more in-code comments corrected beyond the three above: `tests/shimadzu_lattice_peaks.rs`
  documented itself as asserting `m/z == k · 1e-9` while its assertions pin `k / 1e9` (the division
  is normative — `1e-9` is not exactly 10⁻⁹, which is the whole point of that test), and the
  `tof_grid_spectrum` rustdoc had been stranded by a later insertion above `set_observed_mz_range`,
  leaving that function documented by a paragraph about TOF routing. Same defect class as the
  `sanitize_param_groups` split above; the paragraph is back on its function.

## [0.9.10] — 2026-09-03

### Fixed

- **v0.9.9 did not compile on Windows** — a syntax error inside `#[cfg(windows)] mod agilent`, where a
  doc comment split a multi-line `use`. The host cannot parse that module at all, so `cargo build` and
  `cargo test` were green on macOS while the box failed; the release shell chain then carried on with
  the previous binary, so the box silently reported `0.9.8` and the four Shimadzu reconversions ran
  with the wrong executable. The unit test written to cover that helper never ran either
  (`0 passed; 78 filtered out`) because it lived inside the same gated module.
  `agilent_dll_dir` now lives in a new, UNGATED `src/pwiz_layout.rs` with its test, so it compiles and
  runs on every host (`1 passed`, verified); only the FFI stays Windows-gated. Third Windows-only
  break of the day — the durable fix is to require the box to build the exact commit and print the
  expected `--version` before any tag, and to confirm a new test actually ran rather than trusting a
  green suite.

## [0.9.9] — 2026-09-03

### Fixed

- **The Shimadzu "vendor defect" was a STALE LIBRARY, and it is now fixed.** Since 0.9.0 this project
  has documented, in the CHANGELOG, `glue/shimadzu/README.md` and a collaborator reply, that centroid
  intensities on profile-less `.lcd` files come back misaligned against their m/z (shifted 1–7
  positions, the highest-m/z peak dropped), that no API lever reaches it, and that msconvert
  reproduces it byte-identically — so the only remedy was a LabSolutions mzML export. **Every one of
  those statements is true only of `Shimadzu.LabSolutions.IO.IoModule.dll` 3.8.4.6016**, the version
  bundled with the ProteoWizard tree `MZPC_PWIZ_DIR` had been pointed at (the FLASHApp/OpenMS
  third-party bundle: ProteoWizard **3.0.22187, July 2022**). Version **5.0.0.0** of the same library,
  shipped by current ProteoWizard (**3.0.26151** verified), reads those files CORRECTLY. msconvert
  appeared to confirm the defect only because it was driving the same old library.

  Measured on `DIA_Hela_20ng.lcd`, spectra 1/10/100/1000, against the LabSolutions 5.128 SP2 export:

  | reader | peaks | intensities |
  |---|---|---|
  | this converter + 3.8.4.6016 | 611 / 14,299 / 13,557 / 11,360 | shifted 1–7, header scalars at the head |
  | msconvert + 3.8.4.6016 | identical to the above | identical to the above |
  | msconvert + 5.0.0.0 | **612 / 14,300 / 13,558 / 11,361** | **max \|Δ\| = 0**, m/z to 5e-5 (coarse `Mass`) |
  | **this converter + 5.0.0.0** | **612 / 14,300 / 13,558 / 11,361** | **max \|Δ\| = 0**, m/z to **2e-13** (`MassHigh`) |

  Files that DO store profile signal (`Blind_P1_pos_012.lcd`) were always exact, through either
  library. Reader guidance is therefore reversed: use a current ProteoWizard, not the mzML export.

- **The glue can load the newer library at all.** 5.0.0.0 deserialises part of the `.lcd` through
  `BinaryFormatter`, disabled by default since .NET 5, so `LoadData` threw `NotSupportedException`
  inside a `TargetInvocationException` and every file looked unreadable. Enabled with
  `<EnableUnsafeBinaryFormatterSerialization>` in the glue project. The bare
  `RuntimeHostConfigurationOption` form does NOT work — the SDK's own default wins and the generated
  `runtimeconfig.json` still reads `false`. Note .NET 9 removes `BinaryFormatter` outright, so a
  retarget needs a vendor DLL that does not use it. Security: the switch is scoped to this glue, whose
  input is a vendor instrument file the user chose to convert — the same path ProteoWizard itself runs.

- **The Agilent lane no longer pins the whole box to one ProteoWizard layout.** It hard-required
  `<MZPC_PWIZ_DIR>/vendor_api/Agilent`, which only the bundled build provides; the standalone
  installer flattens those DLLs beside `msconvert.exe`. `agilent_dll_dir` probes both (subdirectory
  preferred), so one current ProteoWizard serves every lane. This is what had kept the box on the
  bundle, and thus on the broken Shimadzu reader.

### Known gaps in this release

- The one-shot runtime warning, `glue/shimadzu/README.md`, the 0.9.x entries above and the
  `REPLY-mzpeak-converter-IH2.md` sent to speXtract still describe the defect as inherent and
  unreachable. The CODE is correct as of this release; those TEXTS are not yet corrected, and a
  reader of them will be misled about which library to use. Correcting them, and deciding whether the
  warning should fire at all (ideally only on a known-bad library version, which the glue could report
  over the existing ABI), is the next change.
- Archives converted before this release from a profile-less Shimadzu `.lcd` carry the misaligned
  intensities. Reconvert them with a current ProteoWizard.

## [0.9.8] — 2026-09-03

### Added

- **The fixed-point m/z lattice is no longer Shimadzu-native-only: any input whose centroids are
  vendor integers over a power of ten now gets it, the mzML lane included.** Some vendors' m/z are
  not really floating point — Shimadzu `MassHigh` is an Int64 at 1e-9 Da, its coarse `Mass` field an
  Int32 at 1e-4 Da, and LabSolutions' own **mzML export** writes those same 1e-9 values as f64
  `binary`. The native `.lcd` lane has stored them as `point.tof_index = round(m/z · 1e9)` (Int64,
  DELTA_BINARY_PACKED) since v0.9.0; the mzML lane had to choose between LOSSY numpress-linear and
  67 % more space. Measured on the 4.5 GB LabSolutions `DIA_Hela_20ng` mzML, 279,707,903 centroids:

  | encoding | archive | m/z bytes | lossless |
  |---|---|---|---|
  | delta chunking (today's default on this data) | 2,188,011,754 B | 1,896,603,579 B | yes |
  | numpress-linear | 1,354,604,168 B | ~847 MB | **no** |
  | **m/z lattice (this change)** | **1,311,772,262 B** | **1,034,748,033 B** | yes (bit-exact) |

  i.e. −40.0 % on the archive and −45.4 % on the m/z column against the lossless baseline, and
  smaller than the lossy one. `Blind_P1_pos_012.mzML` (13,200 spectra, 216,742 centroids):
  3,708,762 B → 2,264,008 B, −39.0 %, with all 216,742 m/z reconstructing to the source f64
  **bit for bit** (`mzpeak-convert … --to mzml` back out of the archive: 0 of 216,742 differ).

  - **`src/mz_lattice.rs`** is the vendor-neutral mechanism, parameterised by scale: the detector,
    the per-spectrum guard, the `spectra_peaks` schema (`spectrum_index`, `tof_index` Int64 with
    `LinearMz` + `mzpeak:transform_params = 1/scale`, the f64 `mz` fallback, `intensity`) and the
    `mz_calibration` index block (`"codec": "mz-grid"`). `src/shimadzu_grid.rs` now delegates to it
    at a fixed 1e-9, so that lane's archive shape is unchanged (`tests/shimadzu_lattice_peaks.rs`
    still pins it; its one edit is the reconstruction formula, below).
  - **The detector returns the scale.** `is_fixed_point_lattice` (bool) became
    `mz_lattice::fixed_point_lattice_scale` → `Option<f64>`, naming the COARSEST of 1e3/1e4/1e5/1e9
    that reproduces every sampled value (coarsest first keeps `k` as small as possible; a value on
    the 1e-3 lattice is trivially also on the finer ones). `refine_chunking`'s delta-vs-numpress
    decision is unchanged — it reads the same answer as `.is_some()`.
  - **Nothing is snapped and no spectrum is refused.** The guard is per spectrum and
    all-or-nothing: one value off the lattice (an interpolated apex) and that spectrum's exact f64
    m/z goes to the same facet's `mz` column instead. `tof_index` is NULL on those rows, `mz` is
    NULL on the lattice rows.
  - **Only the peaks facet.** Profile arrays keep the chunked data facet and every existing choice
    (`--layout`, `--chunk-size`, `--no-numpress`, an explicit strategy) exactly as before, so a
    profile-only input is byte-identical. A run with both gets a point peaks facet beside a chunked
    data facet — the mixed layout family this converter writes on purpose (the writer warns).
  - **Precedence and opt-outs.** On the peaks facet the lattice supersedes both numpress-linear and
    delta, because it is lossless AND smaller than either. `--tof-grid` (the sqrt/flight-time grid,
    a different thing) still takes the file where it is asked for and fits. New `--no-mz-lattice`
    (config `no_mz_lattice:`, or `$MZPC_NO_MZ_LATTICE`) turns it off entirely.
  - **The summaries stay real.** A lattice-routed spectrum keeps its m/z array on the
    `MultiLayerSpectrum` — only the facet ROWS become integers — so the writer's own MS:1000285 /
    MS:1000504 / MS:1000505 / MS:1000527 / MS:1000528 derivation is still fed real m/z. Verified,
    not assumed: on `Blind_P1_pos_012` all five columns are identical, value for value, to the same
    file converted with `--no-mz-lattice` (13,200/13,200), and `tests/mz_lattice_mzml.rs` asserts
    that equality on every fixture spectrum. This is the bc8497c regression, which this route must
    not reintroduce.
  - **Reconstruction is the DIVISION, and now exact.** The `mz_calibration` block has said
    `mz_from_tof_index: "tof_index / scale"` since v0.9.0, but the reference reader multiplied by
    the column's `mzpeak:transform_params` (`1/scale`) instead — and those are different numbers:
    `1e-9` is not exactly 10⁻⁹, so `k · 1e-9` is not the correctly-rounded `k / 1e9` for about 40 %
    of `k` (measured on `Blind_P1_pos_012`: 85,706 of 216,742 centroids, up to 1.137e-13 Da). That
    made "lossless" false for the path readers actually took, and would have turned the mzML lane's
    previously bit-exact round trip into a one-ulp-lossy one. `vendor/mzpeak_prototyping/src/
    reader/point.rs` now recovers the integer scale from the params (rounding `1/s` and verifying
    that `1/scale` reproduces `s` bit for bit) and DIVIDES, falling back to the multiply for a
    transform that is not an exact reciprocal. The round trip is bit-exact at every scale, on the
    Shimadzu native archives too, and `tests/shimadzu_lattice_peaks.rs` pins `k / 1e9` where it
    previously pinned `k · 1e-9`.
  - **The per-spectrum guard is no longer scale-blind.** `LATTICE_TOL`, the floor of the guard on
    the SCALED value, was 1e-3 — sized for the 1e-9 lane, where it means 1e-12 Da. At the 1e3/1e4/
    1e5 scales this change adds it would have meant up to 1e-6 Da, i.e. a genuinely off-lattice
    value would have been SNAPPED onto the lattice instead of keeping its f64 — the opposite of the
    stated invariant, and 1000× looser than the detector that armed the route. The floor is now
    1e-6 and both the detector and the guard go through one `on_lattice_scaled`, so they cannot
    drift apart again. No effect on real data: `Blind_P1_pos_012` still routes 13,200/13,200
    spectra and `DIA_Hela_20ng` 21,500/21,500.
  - **A probe-derived scale is checked, and a heavy fallback is no longer silent.** The scale comes
    from six probe spectra but the schema is run-wide, so a spectrum that misses it stores f64 m/z
    in a point column that is neither chunked nor numpressed — correct values, but a run that lands
    mostly there can be BIGGER than the same file with `--no-mz-lattice`. `probe_lattice_scale` now
    re-asks `centroid_lattice` per probe list (the pooled detector does not check the
    non-decreasing-`k` rule), and the post-loop tally warns when more than 10 % of the routed
    spectra kept f64, naming `--no-mz-lattice`. Mixed-lattice input — two different scales in one
    run — is the case that provokes it.
  - **Tests.** 17 unit tests in `mz_lattice` (each of the four scales detected by name, the
    coarsest-wins rule, non-lattice / short / f32-rounded input rejected, the `1/scale` params
    string, the per-spectrum guard at both scales, a coarse-scale value 5e-7 Da off its lattice
    NOT being snapped, an off-lattice spectrum falling back beside an
    on-lattice one, the four-column schema and the calibration block at two scales), two
    scale-binding pins left in `shimadzu_grid`, and `tests/mz_lattice_mzml.rs` — three end-to-end
    conversions through the real binary over two new committed fixtures (`tests/data/
    mz_lattice_1e9.mzML`, one of whose 12 spectra is deliberately off-lattice, and
    `mz_lattice_1e4.mzML`), asserting the index block, the Int64/DELTA_BINARY_PACKED/ZSTD/no-dictionary
    column contract, the reader round trip against the source mzML, the null pattern of the
    `tof_index`/`mz` pair, the summary columns, and that a NON-lattice input converts to
    byte-identical parquet members with the lattice on and off. Both fixtures now span a realistic
    120–1900 Da and the round trip is asserted BIT-FOR-BIT rather than against an epsilon: at
    m/z 512 and above, one ulp is larger than the old `1e-4/scale` tolerance, so that assertion
    could not have told the exact quotient from the one-ulp-off product it now pins.

### Changed

- **An mzML whose centroids are on a fixed-point lattice now converts to an INTEGER m/z axis by
  default.** Its peaks facet carries `point.tof_index` (Int64) with `point.mz` NULL on the routed
  rows, where before v0.9.7 every mzML archive had f64 `point.mz`. `mzpeak-convert`'s own reader
  and mzPeakViewer reconstruct it (the `mz-grid` codec); the other readers in the mzPeak family —
  OpenMS's `MzPeakFile`, mzPeakJ, mzPeakIV, mzPeakExplorer, mzPeakValidator — do not yet, and read
  those cells as 0. Pass `--no-mz-lattice` (config `no_mz_lattice: true`, or
  `MZPC_NO_MZ_LATTICE=1`) for an archive destined for one of them; the flag now applies to EVERY
  lane, the native Shimadzu `.lcd` one included, where it previously did nothing. Which files this
  affects is decided by the data, not the extension: on a ~80-file general-MS sweep exactly the
  Shimadzu LabSolutions exports fire.
- Re-converting a lattice archive through the mzpeak-to-mzpeak filter path is not size-preserving
  (that lane rewrites the peaks facet without the `*_index` writer props, so `tof_index` loses
  DELTA_BINARY_PACKED). Pre-existing — the pre-change binary produces a byte-identical inflated
  archive from the same input — but until now only the Windows-only Shimadzu native lane could
  produce such archives. Tracked separately.

### Fixed

- **Grid-routed spectra shipped `total_ion_current = 0`, no base peak, and NULL observed-m/z
  bounds.** Every route that replaces a spectrum's f64 `m/z array` with an integer axis
  (`tof_index` / `tof`) handed the writer a `BinaryArrayMap` with no m/z, and mzdata derives the
  per-spectrum summaries from m/z + intensity: an m/z-less map folds to `tic = 0`,
  `base peak = (0, 0)`, `m/z range = (0, 0)`. Measured on the published corpus: Shimadzu
  `Blind_P1_pos_012.mzpeak` 13,200/13,200 spectra with TIC 0, `MTBLS5861/HEK_PosOAD1.mzpeak`
  2,092/2,101 (exactly the gridded set — the 9 f64 fallbacks were correct),
  `agilent-qtof/…-S25.mzpeak` 1,502/1,502, and the SCIEX `Sample002.mzpeak` 112,610 gridded rows
  with TIC 0 and NULL base peak. The peak DATA was always intact — recomputing TIC from the archive
  peaks reproduces the LabSolutions oracle exactly, and the archive TIC/BPC chromatograms are
  bit-identical to it — so only these summary columns were wrong. Fixed in both halves:
  - **Converter.** A shared helper (`summarize_points` / `set_spectrum_summary_params` /
    `set_gridded_spectrum_summary`, next to `set_observed_mz_range` in `src/main.rs`) computes
    MS:1000285 total ion current, MS:1000504/MS:1000505 base peak m/z + intensity and
    MS:1000528/MS:1000527 observed range from the (m/z, intensity) pairs the route is about to
    discard, and states them on the `SpectrumDescription`. Applied at every such site: the mzML
    `--tof-grid` lane, the Shimadzu profile grid route, the SCIEX per-spectrum grid, the Agilent
    `MSProfile.bin` grid (m/z reconstructed the way a reader does — polynomial-refined when the
    spectrum has a calibration row), and both timsTOF ims-compact lanes (native + `--bruker-sdk`),
    which had the same defect on all 3,994 frames of PXD059079 2485.d. Ties in intensity resolve to
    the lowest m/z (mzdata breaks them first-in-array; the two coincide on an m/z-ascending source
    array, and lowest-m/z is the reproducible rule on the ims lanes, whose points are grouped by
    mobility scan); a point whose m/z is not finite AND positive can never be the base peak, though
    its intensity still counts towards the TIC; an empty or all-zero spectrum keeps TIC 0 and gains
    NO base peak. The terms REPLACE any the source stated, so a gridded archive agrees with the same
    input converted without the grid (`swath.api-sample-centroid.mzML` declares a profile-mode
    `MS:1000285` of 1.184903e6 where its own centroid points sum to 272,543).

    On a DUAL Shimadzu scan (profile trace + centroid list, the shape of both published `.lcd`
    archives) the stated summary is the PROFILE SIGNAL SPAN — the points written to the
    `spectra_data` facet, not the zero-padded source array and not the centroid list riding
    alongside. That is what the writer derives for the same file with `--tof-grid` off (the raw
    array map wins over the peak list) and what its own `base_peak_mz` precedence already used, so
    the two lanes describe the file identically. Concretely, `Blind_P1_pos_012` spectrum 0 now
    reports 13,220 (profile), not 12,877 (centroid); the TIC/BPC chromatograms are built from
    `peaks()` and stay centroid-derived at 12,877, a split that predates this change. The published
    `HEK_PosOAD1.mzpeak` settles it from within: its 9 never-broken rows (the off-lattice spectra
    kept as f64) carry the PROFILE sum exactly — row 149 is 672,849 profile vs 607,167 centroid,
    and the column says 672,849 — so stating the profile sum on the other 2,092 makes the column
    mean the same thing on every row of the file.
  - **Vendored writer (defence in depth).** `writer/visitor.rs` now falls back to the explicit
    MS:1000285 / MS:1000504 / MS:1000505 params — the same fallback the observed-m/z range already
    had — at both the spectrum and the wavelength builder, so no future lane can ship zeros. The
    gate names the CAUSE, "the raw arrays carry signal on a non-m/z axis", rather than the symptom
    "no summary came out anywhere". Both halves matter: a dual `.lcd` scan keeps its centroid
    `PeakSet` through the grid route, so a symptom gate would skip the fallback and leave the two
    published Shimadzu archives at TIC 0; and an mzML `defaultArrayLength="0"` scan still carries
    MS:1000285/504/505 in its header, so a symptom gate would stamp a measurement onto a row with
    zero data points and zero peaks. A spectrum whose raw arrays DO carry m/z is untouched, and a
    genuinely empty spectrum still gets NULL bounds, no base peak and TIC 0 even when its header
    states otherwise.

  Verified on this host: `swath.api-sample-centroid.mzML --tof-grid on` went from 201/201 spectra
  with TIC 0 and a NULL base peak to 0/201, with all five summary columns now bit-identical to the
  `--tof-grid off` lane; PXD059079 2485.d went from 3,994/3,994 frames with TIC 0 to 0/3,994 on
  BOTH ims lanes (compact and `--ims-chunked`), the TIC column matching the sum of the archive's own
  stored points to Float32 precision (max relative error 5.8e-8) and the base peak lying inside the
  observed range on all 3,994 rows. No ordinary lane moved: the 31 MB Thermo FT-ICR mzML
  (4,880 spectra, 2,847 of them empty) and the Waters `DDA_IsolationWindow.mzML` (2 empty spectra)
  are byte-for-byte unchanged in all five summary columns against the pre-fix binary. The Shimadzu
  and Agilent `.d`/`.lcd` lanes are Windows-only and must be re-measured on the Flash box.

### Removed

- **The reflective Shimadzu reader dump (`MZPC_SHIMADZU_DUMP_READER=1`) is gone.** It walked the
  vendor `DataObject` graph invoking every public property getter, and those getters make the vendor
  library rewrite the `.lcd` it is reading: measured on a copy of `HEK_PosOAD1.lcd`, the size stayed
  at 63,188,992 B but 33,661 bytes changed across the OLE2 header and directory sectors, five streams
  under `Mass Data Load Format` were DELETED (including `Profile Load Parameter`, which is why the
  next profile read failed with `E_FAIL`), and two storage timestamps were reset — while no stream's
  content changed. `IDataIO.LoadData` has no read-only overload, so a lazy getter commits straight to
  disk. The lever had already served its purpose (finding scan windows and instrument identity) and
  nothing depends on it. The conversion path calls only readers plus `IO.Close` and does not write;
  the read-only diagnostics (`MZPC_SHIMADZU_PROBE`, `_FETCH`, `_DUMP`) are unaffected.

## [0.9.7] — 2026-09-03

### Added

- **SDK-verified (2026-09-03):** Bruker's own `tims_index_to_mz` (timsdata SDK, via
  `MZPC_TDF_SDK_GOLDEN` on the Flash box) agrees with the archive's per-frame pair to **1.0e-7 ppm**
  on 240 (frame, tof) points over 12 frames of PXD059079 2485.d; the run-wide chord is 4.28 ppm off.
  Pinned corpus-free by `sqrt_linear_pair_matches_the_vendor_sdk_goldens` with the fixture
  `tests/fixtures/tdf_2485_sdk_golden.json`.
- **timsTOF ims-compact: exact per-frame `tof_c0`/`tof_c1` when the vendor calibration is
  sqrt-linear (`C2 = 0`).** The Bruker ModelType-1 model (speXtract, 2.5e-5 ppm vs the SDK) is
  `C2·u² + (1e6/√C1_eff)·u + (C0 − t_ns) = 0`, `m/z = u²`, with `C1_eff` temperature-corrected
  per frame; when `C2 = C3 = C4 = dC2 = 0` it is EXACTLY `m/z = (c0 + c1·tof)²` per frame with
  `c1 = DigitizerTimebase·√C1_eff/1e6`, `c0 = (DigitizerDelay − C0)·√C1_eff/1e6`. Both ims-compact
  lanes (native timsrust and `--bruker-sdk`) now resolve each frame's `MzCalibration` row
  (`Frames.MzCalibration → Id`, `Frames.T1` for the temperature) and, when EVERY referenced row
  is of that form — `C2`/`C3`/`C4`/`dC2` STORED as numeric zeros: a NULL or text cell reads as 0
  for the informational model but is a missing term, not a zero, and keeps the run on the chord,
  as the reference `TdfMzCalibration.h` refuses it — attach the pair as
  per-spectrum Float64 params `tof_c0`/`tof_c1` (`TOF_C0_CURIE`/`TOF_C1_CURIE`, the sqrt-grid
  lanes' columns), stamp the `tof` column with `mzpeak:transform_params_per_spectrum =
  "tof_c0,tof_c1"` and add `per_spectrum: "tof_c0,tof_c1"`, `exact_per_spectrum: true` and a
  note to `ims_calibration` (`a`/`b` and `exact: false` kept for legacy readers). A frame whose
  `Frames.T1` is NULL cannot be evaluated (the vendor library would see 0 K through
  `sqlite3_column_double`, ~5e-4 on `C1`, or drop the term — unknowable) and gets NO pair: NULL
  `tof_c0`/`tof_c1` cells, which both the vendored reader and the viewer already treat as "chord
  for this spectrum"; the count is recorded as `ims_calibration.per_spectrum_chord_frames`, and
  `exact_per_spectrum: true` is a per-spectrum statement (a spectrum WITH the pair is on the
  model). Any `C2 ≠ 0` row → no columns, no keys, archive unchanged. The `--bruker-sdk` lane
  claims exactness only when the `T1`/`MzCalibration` columns were actually read (`read_frames`
  now reports it), mirroring the native lane's `table.t1.len() == frames.len()` guard — a TDF
  without them stays on the chord on both lanes. `src/bruker_native.rs`: `TdfMzCalibrationRow`
  (`tof_to_mz` general formula, cancellation-free quadratic; `is_sqrt_linear`;
  `sqrt_linear_coeffs`; `quadratic_terms_stored`), `read_mz_calibration_rows` (NULL → 0 +
  stored-ness), `exact_tof_coeffs` / `exact_tof_coeffs_for` (all-or-nothing on the model,
  per-frame `None` for NULL `T1`, self-checked against the general formula), `ExactTofSummary`,
  `add_exact_tof_params`; `NativeTofReader.exact_tof` + `observed_mz_range` on the exact pair;
  `src/bruker_sdk.rs` `TdfSdkReader.exact_tof`; `src/main.rs` `write_ims_compact_archive*`
  gain `exact_per_spectrum: Option<ExactTofSummary>`. The vendored reader's per-spectrum fixup
  (`reader/point.rs reconstruct_per_spectrum_grid_mz`) keys on the `SqrtMzFromTof` array index
  entry, not on an array name, so it covers ims-compact's `tof` column — but it only ran on the
  PROFILE facet, and ims-compact keeps its points in the PEAKS facet (see Fixed below);
  `mzpeak-convert ARCHIVE -o x.mzML` now emits the ModelType-1 m/z. On PXD059079 2485.d (one
  row, `C2 = 0`): 3,994/3,994 frames carry the pair, `(c0 + c1·tof)²` vs the model 5.9e-16
  relative, chord off by up to 4.29 ppm; the vendored reader's m/z (654,681 points over 5 frames,
  flat and `--ims-chunked`) and the mzML export's (577,096 points, back on the integer tof
  lattice to 1.2e-10 bins) sit on the per-frame pair, 4.2–4.3 ppm from the chord. Caveat: the
  ModelType-1 formula is SDK-verified on `C2 ≠ 0` rows only (all 60 goldens), so the `C2 = 0`
  branch reproduces the FORMULA exactly and is not yet itself checked against `tims_index_to_mz`;
  a `MZPC_TDF_SDK_GOLDEN` dump of 2485.d from the box, dropped in as
  `tests/fixtures/tdf_calibration_golden_c2zero.json`, is picked up by
  `c2_zero_sdk_goldens_match_the_sqrt_linear_pair` (< 1e-4 ppm per point; the test says
  "skipping" until the fixture exists).
- `MZPC_TDF_SDK_GOLDEN=<out.json>` (`--bruker-sdk` TDF conversions, Windows/Linux): samples the
  SDK's `tims_index_to_mz` at up to 240 points (frame 1, last, 10 evenly spaced × 20 tof values
  over `0..DigitizerNumSamples−1`; `bruker_native::sdk_golden_sample_plan`) and writes
  `{file, digitizer_num_samples, mz_calibration, points: [{frame, t1, t2, cal_id, tof, mz_sdk}]}`
  (`TdfSdkReader::dump_sdk_golden`). Zero cost unset; never fails the conversion. Manual §8/§10.
- Tests: `bruker_native::exact_tof_calibration_tests` — the derived pair reproduces the
  ModelType-1 formula at tof 0/1e5/3e5/6.36e5 to 1e-12 relative at a frame `T1` ≠ row `T1`, the
  quadratic branch reproduces all 60 speXtract SDK goldens (`tests/fixtures/
  tdf_calibration_golden.json`, BSD-3) to < 1e-4 ppm, NaN on out-of-model input, per-frame
  resolution (NULL/NaN `T1` → no pair, NULL id, mixed rows, unknown id, unstored quadratic
  terms), sqlite NULL/text `C2`/`C3`/`C4`/`dC2` → chord and NULL `Frames.T1` → no pair on a
  synthetic TDF, sampling-plan shape, the fixture-gated `C2 = 0` SDK golden check;
  `tests/contract_strings.rs ims_compact_per_spectrum_exact_pinned` pins the viewer contract
  (`per_spectrum`/`exact_per_spectrum`/`per_spectrum_chord_frames` keys, the
  `mzpeak:transform_params_per_spectrum` stamp, the `tof_c0`/`tof_c1` column names behind the
  `_tof_c0`/`_tof_c1` suffix the viewer matches, and the MS:4000900/4000901 accessions);
  `tests/tdf_exact_tof_calibration.rs` (corpus-gated, ~3 s) converts 2485.d with the default
  lane and asserts the `ims_calibration` keys, the pair on all 3,994 frames, 50 frames × 10 tof
  values vs the model < 1e-12, the vendored reader's peak-facet arrays
  (`get_spectrum_peak_arrays_for`) AND the collapsed `get_spectrum` peak list equal to the
  per-frame reconstruction (not the chord) with the chord > 1 ppm off, the mzML export's m/z back
  on the integer tof lattice of the per-frame pair, and the same on an `--ims-chunked` archive
  (chunk-reader branch).
- The viewer counterpart (mzPeakViewer `packages/core`: per-spectrum exact pair on every ims-compact
  tof → m/z path and the XIC) is recorded in `~/Claude/mzPeakViewer/CHANGELOG.md`, not here.

### Fixed

- **Vendored reader: per-spectrum sqrt TOF-grid m/z on the PEAKS facet.** The per-spectrum
  `tof_c0`/`tof_c1` fixup (`reader/point.rs reconstruct_per_spectrum_grid_mz`) ran only on the
  profile facet (`get_spectrum_arrays`, and `get_spectrum`'s post-pass over `spectrum.arrays`);
  ims-compact stores its points in the peaks facet, whose four read branches (single row group
  via the peak cache, multi row group, and both chunked paths) materialised the run-wide chord and
  collapsed straight into a `PeakDataLevel` — so every consumer of an ims-compact archive
  (`get_spectrum`, `mzpeak-convert ARCHIVE -o x.mzML`) stayed on the chord no matter what
  `spectra_metadata` carried. `MzPeakReaderType::get_spectrum_peaks_for` now goes through a new
  `get_spectrum_peak_arrays_for` (public: the peak-facet arrays with the integer `tof` still
  alongside the reconstructed m/z), which applies the per-spectrum fixup before the collapse when
  the facet's grid column is `SqrtMzFromTof`; `get_spectrum` hands it the description params it
  already read (no second metadata row fetch). Same on the async reader (that feature does not
  build in this checkout for unrelated reasons — missing `AsyncChunkReader` — so it is mirrored,
  not compiled). The now-unused `PointDataReader::get_peak_list_for` (sync + async) is gone.
  `vendor/mzpeak_prototyping/src/reader.rs`, `reader/object_store_async.rs`, `reader/point.rs`.
  Two consequences to know about: (1) the fixup is gated on the grid column's
  `mzpeak:transform_params_per_spectrum` stamp, read from the peaks facet's footer schema that
  is already in hand (`reader/point.rs schema_declares_per_spectrum_grid`, unit-tested on nested
  point and chunk schemas) — so the stamp the converter has written since the sqrt-grid lanes is
  now load-bearing, and a legacy chord-only ims-compact archive neither re-reads the
  spectrum-metadata row per spectrum nor changes output (verified: a v0.9.6-built 2485 archive
  exports the same chord lattice through the new reader); (2) every OTHER `SqrtMzFromTof` peaks
  facet gets the per-spectrum pair too: native SciEX (`point.tof_index` with the run-wide `0,1`
  placeholder) previously yielded NO m/z on the peaks facet, so `get_spectrum` returned
  `PeakDataLevel::Missing` and the mzML export of a SciEX archive was empty — it now yields a
  Centroid peak list on the spectrum's own `tof_c0`/`tof_c1`; Agilent tof-grid archives
  previously collapsed every spectrum on the FIRST spectrum's chord hint and now use each
  spectrum's own pair (the polynomial refinement the viewer applies is still not applied by the
  vendored reader). Neither lane is exercised on the macOS host; the box's SciEX `.wiff` →
  `.mzpeak` → mzML round trip is the check.

### Changed

- `tools/compare_lcd_native_mzml.py` (the Shimadzu native-lane release gate) reads the v0.9.5+ lattice
  centroid facet (`point.tof_index` × 1e-9 with the f64 `point.mz` fallback) and slices the point layout
  at spectrum boundaries instead of one boolean mask per spectrum (280 M rows × 21,500 spectra never
  finished). On the v0.9.6 DIA_Hela_20ng archive it reports the same vendor-defect signature as on the
  0.9.4 f64 archive and max |Δm/z| 2.27e-13 against the LabSolutions export.

## [0.9.6] — 2026-09-02

### Added

- **timsTOF isolation-window mobility band now carries accessions (MZP:1000006 / MZP:1000007).**
  The `isolation window inverse reduced ion mobility lower/upper limit` params on every selected
  ion (`src/bruker_native.rs` `add_isolation_mobility_band`) were name-only because PSI-MS has no
  term for an isolation window's 1/K0 bounds and mzdata's CURIE `Display` panics on a non-PSI
  prefix. They are now the converter's provisional `cv/mzpeak.obo` terms, represented as
  `Unknown`-CV CURIEs and rendered `MZP:` by the vendored writer/reader (`param::curie_to_string` /
  `parse_curie`). Unit stays MS:1002814. Both ims-compact lanes (native, `--bruker-sdk`) and the
  `--no-ims-compact` lane write them; on PXD059079 2485.d: 15,977/15,977 selected ions,
  `lower <= ion_mobility_value <= upper` everywhere, validator PASS on both lanes.
- The archive `cv_list` lists the MZP vocabulary
  (`{id: MZP, full_name: "mzPeak converter provisional controlled vocabulary", version: 0.1.0,
  uri: …/cv/mzpeak.obo}`) on every timsTOF conversion — also an MS1-only run that never writes a
  band; the entry is spec-legal and costs one row (`ensure_mzp_cv` in `main.rs`;
  `mzpeak_prototyping::param::mzp_cv_entry` / `ensure_mzp_cv_entry`).
- `tests/tdf_ims_window_band.rs` (corpus-gated, ~10 s): converts 2485.d both ways, asserts the
  band + accession on every selected-ion row of both archives, lane agreement on 1/K0 and band to
  1e-9, the pinned ModelType-2 value on frame 2 / m/z 1276.05, the spectrum-level
  `ion mobility lower/upper limit` pair ordered and equal to the band wherever present,
  `--no-tims-recalibration` giving the same (linear, 1.317349) value in both lanes, and a
  panic-free mzML export with the band as `userParam`. Unit tests: MZP CURIE string/JSON round trip (vendored `param.rs`),
  writer→reader round trip + demotion + mzdata mzML write of an MZP param (`main.rs`),
  `TdfMobilityRemap` arithmetic and band ordering (`bruker_native.rs`).
- Two-row `MzCalibration` fixture (`bruker_native::vendor_mz_calibration_tests::
  two_calibration_rows_select_per_frame_and_null_frame_is_tolerated`): both rows carried verbatim
  in `vendor_mz_calibration`, `tdf_mz_calibration_id` selects the right row per frame, and a
  `Frames` row with NULL `T1` yields no per-frame calibration for that frame only (no abort, no
  index shift).

- `tests/tmp_cleanup.rs`: a conversion whose final rename fails (the output path is an occupied
  directory, `--force`) exits non-zero and leaves no `<out>.mzpeak.tmp`; unit tests for the guard's
  drop / finish / failed-rename paths, the panic hook, and the vendor-reader tally
  (`vendor_reader_tally_counts_written_spectra_not_probes`).
- **User manual:** the Shimadzu native lane (§6, §8, §9, §10, §11 — `MassHigh` vs the coarse
  `Mass`, `MZPC_SHIMADZU_COARSE_MZ`, the per-spectrum sqrt grid and the Int64 centroid lattice with
  their index blocks and the per-facet reader rule, measured sizes and fidelity, the vendor
  centroid-intensity defect on profile-less `.lcd` files *[that manual text described the defect as
  inherent; corrected after 0.9.9 — it is specific to `Shimadzu.LabSolutions.IO` 3.8.4.6016]*),
  `--representation` in the option table,
  and for timsTOF: `ims_calibration.exact = false` with the chord's measured error, and the
  multi-precursor pairing rule. `glue/shimadzu/README.md` gains a "What the archive stores"
  section; the viewer compliance reply an addendum on resolving integer axes per facet.

### Fixed

- **A failed conversion no longer leaves `<out>.mzpeak.tmp` behind.** Every lane writes to the
  tmp and renames it into place at the end, and any failure in between — a writer error, the rename
  itself, or the peak-writer-open panic introduced in 0.9.5 (which fires on the main thread before
  the ims-compact writer thread exists) — left the partial file beside the missing output. A
  `TmpGuard` (`main.rs`) now owns the tmp in all six lanes (mzML/imzML/Thermo, TOF-grid, Agilent
  grid, ims-compact, SciEX grid, and the shared vendor-reader path used by TSF/BAF/SDK/Agilent
  MIDAC/Waters/Shimadzu): it is removed when the guard drops on an error and, because the release
  profile is `panic = "abort"` and runs no destructors, by a panic hook that sweeps the in-flight
  tmp files (all of them under abort; only the panicking thread's own under unwind, so a caught
  panic in a test process cannot remove another conversion's file). The successful rename is the
  only thing that disarms it. The output path is never touched: the `--force`, in-place and
  nested-output refusals are as before. The sanitized copy `sanitize_param_groups` writes for an
  mzML with empty `<referenceableParamGroup/>` elements (`mzpc-san-*.mzML` in the temp dir) is now
  an RAII guard too (`SanitizedTemp`): it used to survive every failed conversion and every
  `-o x.mzML` export (`tests/tmp_cleanup.rs::failed_conversion_leaves_no_sanitized_copy_behind`).
- **Shimadzu run summary counted the schema probes.** `convert_vendor_reader` fetches up to six
  spectra through the lane's routing closure before the write loop to sample the facet schema, and
  the "N spectra on the sqrt grid / on the 1e-9 m/z lattice" counters lived in that closure, so the
  logged totals exceeded the spectrum count by the probe count (13,206 for the 13,200-spectrum
  Blind_P1_pos_012). Each spectrum now reports its route (`FacetRoutes` on `VendorSpectrum`) and
  the counting moved into the write loop of the host-independent `convert_vendor_reader`
  (`FacetTally`), which also logs the summary; `shimadzu_grid_route` lost its counter arguments and
  its `#[cfg(windows)]` (only the `.lcd` reader is Windows-only), so the routing compiles and is
  tested on every host. Archives are unchanged.

- **Viewer (`mzPeakViewer/packages/core`): the non-engine spectrum readers decode grid-encoded
  facets instead of reading the null-filled `mz` verbatim.** Since the Shimadzu Int64 `mz-grid`
  lattice landed, the engine's `reconstructSpectrum` resolved the grid per facet, but two readers
  still took `centroids[i].mz` / `dataArrays["m/z array"]` as-is — `src/reader/arrays.ts
  harvestDataArraysOrNull` (the ion-image / mean / ROI source read) and `src/reader/explorer/
  browse.ts getSpectrumArrays` (the Browse tab) — and on a lattice archive saw the 0 that mzpeakts
  materialises for the NULL fallback column; the previous fix wave turned that into a throw
  (`assertNoGridAxis`). Both now decode each facet through a new engine export,
  `readFacetSignal` (`src/engine/spectrum.ts`) — the same per-facet resolver (`resolveFacetGridMz`)
  and ims-compact calibration the Spectra view uses, BigInt axes coerced — and only fall back to
  `assertNoGridAxis` when no resolver exists for the file at all; a facet whose rows need an axis
  its resolver cannot supply throws the new `UnresolvedGridAxisError` instead of returning zeros.
- **Viewer: the grid-axis rule is now per row on BOTH facets, independent of row order.** `mz`
  finite and > 0 wins, the axis is authoritative only where `mz` is the null fill (absent / null
  / 0). A fallback f64 spectrum inside a lattice facet arrives either with NO axis key at all
  (mzpeakts drops a column that is all-null within the selected rows — the most likely shape,
  as for the Int32 profile case) or, where a NULL Int64 cell is materialised, as `tof_index 0n`
  beside its real `mz`; either way it is read from `mz` and never reconstructed from the zero
  (the converter routes per spectrum, so the real archives are homogeneous per spectrum — blind
  / hek / d100: 0 mixed spectra — and the mixed shapes are defensive). `readCentroids` located
  the axis column from row 0 only, so a fallback row FIRST followed by a gridded row read the
  gridded row's null-fill 0 verbatim as m/z 0; the axis is now located from the first gridded
  row. `readDataArrays` previously let the axis win over any `m/z array` and, with no profile
  resolver, fell through to the zero-filled `m/z array` silently — both closed. Pre-lattice
  Shimadzu archives (`tof_calibration` only, plain f64 centroids) keep reading their centroids
  verbatim. Unit tests: `src/reader/arrays.test.ts` (synthetic readers with bigint axes, both row
  orders, absent-axis fallback); smoke on the real lattice + pre-lattice archives showed every
  sampled spectrum non-zero, ascending and value-equal to the engine on all entry points.
- **Viewer: the `mz-grid` codec multiplies by `1/scale` instead of dividing by `scale`.** The
  archive's Parquet-level contract is a multiplier (`point.tof_index` MS:1003824 with
  `transform_params [1e-9]`; the reference reader computes `s · k`, `vendor/mzpeak_prototyping/
  src/reader/point.rs`) and `k / 1e9` differs from `k · 1e-9` by 1 ulp on ~40 % of lattice
  values (100000123456 → 100.000123456 vs 100.00012345600001), so the viewer was 1 ulp off every
  other conformant reader — and off the converter's own `--to mzml` export — on the same archive.
  `1/1e9 === 1e-9` and `1/1e4 === 1e-4` exactly, so `axis * (1/scale)` is bit-identical to the
  transform (0 mismatches over 1e6 random lattice values). Round lattice values now read as the
  reference reader's value (5e11 → 500.00000000000006, not 500); ordinary display formatting hides
  it. Spec follow-up (not viewer work): `index-file.md` still lists only `tof_calibration` /
  `ims_calibration` / `vendor_files` / `vendor_metadata` — `mz_calibration` (`{codec: mz-grid,
  scale}`) and `vendor_mz_calibration` are undocumented, and `signal-data.md` §grid says the
  transform applies when the rank-0 axis is "not stored at all", whereas the lattice facet stores
  an all-NULL `mz` beside the axis (null-marking would tell a generic reader to interpolate).
  Needs: both blocks in the index table, and the rule "a null-filled rank-0 axis MAY sit beside an
  MS:1003824/MS:1003825 grid column; where the rank-0 value is NULL the grid column is
  authoritative, no null-marking interpolation".

- **The two timsTOF lanes disagreed on a selected ion's 1/K0 by up to 0.03 Vs/cm².** For the same
  dia-PASEF window (frame 2, m/z 1276.05 of 2485.d) ims-compact wrote 1.332429 and
  `--no-ims-compact` 1.317349. Both are the window's scan midpoint `(ScanNumBegin+ScanNumEnd)/2`
  (this file has no `Precursors` table); the difference is the calibration: the native lane
  evaluates the vendor ModelType-2 `TimsCalibration` (`src/tims_mobility.rs`, the model
  `timsdata`'s `tims_scannum_to_oneoverk0` implements, validated to ~1e-3 against the SDK), while
  mzdata 0.66.6 builds every 1/K0 it attaches as a *param* — the selected ion's MS:1002815, the
  scan-level midpoint and the frame's `ion mobility lower/upper limit` — from timsrust's LINEAR
  nominal-range interpolation (`io/tdf/reader.rs:1487,1527,1607-1641`), even though its own signal
  arrays use ModelType-2 (`io/tdf/arrays.rs:73`). The `--no-ims-compact` lane now inverts the
  (exactly invertible) linear map back to the scan position and re-evaluates the ModelType-2 model
  (`bruker_native::TdfMobilityRemap`, applied in `convert_file`); both lanes agree to 4e-16 on all
  15,977 windows. mzdata's spectrum-level `ion mobility lower/upper limit` spelling is kept: the
  pair is remapped AND put in order — mzdata emits it inverted (`lower` = convert(ScanNumBegin),
  `upper` = convert(ScanNumEnd), and 1/K0 falls with the scan index: 15,977/15,977 MS2 spectra of
  the v0.9.5 archive had `lower > upper`), so the archive no longer carries a negative-width
  spectrum-level window beside the correctly ordered selected-ion band. The selected ion
  additionally gets the MZP:1000006/7 band. `--no-tims-recalibration` is honoured on this lane
  too (the params then stay on timsrust's linear map, as in the ims-compact lane — the lanes agree
  either way; the mzdata arrays cannot be switched and the warning says so), and an unreadable
  `TimsCalibration` table degrades to the linear values with a warning instead of dropping the
  band (as in the native lane). Remaining, separate: the mzdata lane's mobility *arrays* use
  mzdata's own unanchored ModelType-2 form, ≤5e-4 Vs/cm² from `tims_mobility.rs` (1.467115 vs
  1.466959 at scan 0).
- `mzpeak-convert ARCHIVE -o x.mzML` (and the native-reader `--to mzml` paths) no longer panic on
  an MZP accession: `demote_mzp_params` strips the CV binding so the term is written as a
  `userParam` (name + value + unit), since mzdata's mzML writer unwraps `curie().to_string()`.

## [0.9.5] — 2026-09-02

### Added

- **timsTOF ims-compact archives now carry the vendor's exact TOF→m/z calibration.** Until now the
  archive held only `ims_calibration.a/b` — timsrust's two-point chord, through
  (`MzAcqRangeLower`, 0) and (`MzAcqRangeUpper`, `DigitizerNumSamples`) on most files but through a
  ±5 Th widened range on `Bruker otofControl` TDFs, so do not re-derive it from `GlobalMetadata`;
  speXtract measured it at −5…−11 ppm (m/z dependent) against Bruker's SDK — and the exact model was
  reachable
  only through the embedded `vendor/analysis.tdf.gz`; `--no-vendor` archives lost it entirely. Two
  additions, both lanes (native timsrust and `--bruker-sdk`), cost ≈13 numbers per calibration row
  plus 3 values per frame:
  - a `vendor_mz_calibration` index block: every `analysis.tdf` `MzCalibration` row **verbatim**
    (`Id, ModelType, DigitizerTimebase, DigitizerDelay, T1, T2, dC1, dC2, C0…C4` — all columns,
    as stored, so future schema columns ride along), the `GlobalMetadata` constants the chord is
    built from (`DigitizerNumSamples`, `MzAcqRangeLower/Upper`), the exact per-frame column names,
    and the ModelType-1 expression readers are expected to evaluate (speXtract v0.2.0, verified to
    2.5e-5 ppm against the Bruker SDK):
    `t_ns = tof·DigitizerTimebase + DigitizerDelay`, `C1_eff = C1·(1 + dC1·(T1 − T1_frame)/1e6)`,
    `t_ns = C0 + (1e6/√C1_eff)·√mz + C2·mz`, solved for √mz;
  - three per-frame `spectra_metadata` columns, `…_tdf_t1`, `…_tdf_t2`, `…_tdf_mz_calibration_id`
    (`Frames.T1`, `T2`, `MzCalibration`), because the model is temperature-compensated per frame
    (T1 drifts ~3 mK within PXD059079 2485.d) and a run may reference more than one calibration
    row. Nulls on a TDF whose `Frames` lacks the columns; the block is best-effort (a TDF without
    the table still converts).
  `ims_calibration` is unchanged and remains the reader contract; the exact model sits beside it.
  Verified on PXD059079 2485.d (ModelType 1, `C2 = 0`, 3,994 frames, one calibration row): rows
  and per-frame values bit-identical to `analysis.tdf`, present with `--no-vendor`; on this file the
  chord runs from +3.2 ppm (tof 0) to −4.2 ppm (top of range) against the exact model.

### Fixed

- **A spectrum with several precursors got all of its selected ions on the first one.** The
  precursor/selected-ion join key `(source_index, precursor_index)` is not unique for such a
  spectrum — dia-PASEF writes two precursors per MS2 frame with the same pair on each row — so the
  reader's scan matched the first precursor every time and its siblings came back empty. Two fixes:
  the precursor sort is stable (an unstable sort on the tied key also reordered the precursors
  against the ions they were being matched to), and where a spectrum's precursor and selected-ion
  counts agree, the ions are paired positionally in row order, which is the only reading the archive
  supports. Where the counts differ — one precursor with several ions (SPS-MS3), or ions missing —
  nothing is assumed and the previous behaviour stands. Round-tripping PXD059079 2485.d to mzML now
  gives exactly one ion on each of its 15,977 precursors (previously patterns like 0,0,0,0,5).
  Pinned by `tests/multi_precursor_roundtrip.rs`. Found by the speXtract IH2 analysis; the
  underlying ambiguity is a spec matter — the key needs a per-spectrum precursor ordinal to be
  unique — and is unchanged here.

- **A failed peak-writer open no longer produces a silently wrong archive.** Both writers logged the
  failure and fell back to a default `(m/z f64, intensity f32)` point peak writer that cannot describe
  a chunked or grid facet: on diaPASEF that killed the parallel encoder mid-run (`--ims-chunked` on a
  TDF, before the layout-family check became a warning in 0.9.3), and on a DDA `.d` it exited 0 with
  all-null m/z and the real data in a 163 MB `auxiliary_arrays` blob. There is no correct archive on
  that path, so the writer now refuses to write one.

### Changed

- **Shimadzu native lane stores centroid m/z as an exact Int64 lattice.** The vendor's
  `MassHigh` is an Int64 at 1e-9 Da, so every centroid is `k = round(m/z · 1e9)` exactly — one
  delta-packed integer per peak instead of an f64 whose deltas are all distinct. `spectra_peaks`
  (point layout) now carries `point.tof_index` Int64 (`LinearMz`, `mzpeak:transform_params =
  "1e-9"`, dictionary off + DELTA_BINARY_PACKED via the writer's `*_index` rule), a Float64
  `point.mz` fallback that is NULL on lattice rows, and `point.intensity` Float32 as before; the
  facet is never chunked or numpressed. Every spectrum is checked on its own (`|m/z·1e9 − k| <
  max(1e-3, 8 ulp)` on every point — the relative term keeps the margin at the top of a wide
  Q-TOF range, where the coarse `Mass` path's double rounding approaches 1e-3 — and `k`
  non-decreasing) and one that fails keeps f64 m/z in the same facet — nothing is snapped,
  nothing is refused; a run in which no centroid list passes the guard is logged as a warning,
  and an empty scan counts as nothing-to-route, not as kept-f64. `--representation profile`
  declares neither the facet nor the block. `mzpeak_index.json` gains an `mz_calibration` block
  (`{"codec":"mz-grid","scale":1e9,"vendor":"shimadzu","lossless":"tof_index","applies_to":
  "spectra_peaks",…}`) beside the profile facet's `tof_calibration`; the vendored reader
  reconstructs m/z from the column metadata alone (`m/z = 1e-9 · k`), the viewer's existing
  `mz-grid` codec from the block. `MZPC_SHIMADZU_COARSE_MZ=1` (`Mass`, 1e-4 Da) lands on the same
  lattice as multiples of 1e5 and takes the same route. The profile facet (per-spectrum sqrt grid),
  precursors, scan windows, instrument configuration and the source SHA-1 are unchanged.
  Measured on the box, every spectrum of all four reference files on the lattice with zero f64
  fallbacks, and peak for peak identical to the f64 archives (ids, intensities, and the lattice
  reproduces each m/z exactly; DIA 20ng 279,686,550 peaks, 100ng 278,399,598): archive sizes
  Blind 5,239,837 → 3,794,397 B, HEK 28,959,271 → 23,914,635 B, DIA_Hela_20ng 2,187,984,551 →
  1,311,817,690 B (m/z column 1.90 GB → 1.03 GB; 553 MB at the old 1e-4 lattice),
  DIA_Hela_100ng 2,198,869,148 → 1,324,910,848 B. Writer: the vendored
  `MzPeakWriterType` gains `write_spectrum_with_peak_arrays`, which lets a profile spectrum hand
  its centroid list to the custom peaks schema as raw arrays — `write_spectrum` could only route
  a peak SET as f64 `CentroidPeak` columns. Pinned by unit tests in `src/shimadzu_grid.rs` and
  `tests/shimadzu_lattice_peaks.rs` (synthetic archive with the real two-facet shape — Int32
  sqrt-grid `tof_index` in `spectra_data` beside the Int64 lattice `tof_index` in
  `spectra_peaks` — through the vendored writer, read back with the vendored reader including
  the per-spectrum sqrt fixup, column encodings inspected with the parquet crate).

## [0.9.4] — 2026-09-02

### Fixed

- **0.9.3 did not compile on Windows.** `MZ_ARRAY` was imported for the `#[cfg(windows)]` Shimadzu
  grid path only, and the import had been dropped as unused on other hosts. No other change; 0.9.3
  archives (none were built) would have been identical.

## [0.9.3] — 2026-09-02

### Fixed

- **Numpress-linear data facets were written UNCOMPRESSED.** The all-null-twin prune backstop
  rewrote the finished peak facet with parquet's default `WriterProperties` (no ZSTD, no
  byte-stream-split, no delta packing, Parquet 1.0, encryption dropped) and a numpress facet always
  tripped it — its `mz_chunk_values` column is empty by design beside `mz_numpress_linear_bytes`
  — so `--zstd-level` had no effect on any numpress archive (DIA_Hela_20ng: ~380 MB of the mzML-lane
  archive). The rewrite now re-applies the facet's own properties, skips chunk facets altogether
  (nothing to prune, no 1 GB re-encode), and drops the pruned columns from `spectrum_array_index`
  instead of leaving an entry that pointed at a column that no longer existed. Pinned by
  `tests/data_facet_compression.rs`. Every numpress archive written since the backstop landed is
  affected; the corpus rebuild under this release covers them.

### Changed

- **Shimadzu native lane reads the vendor's high-resolution m/z.** Each vendor point carries a
  coarse `Mass` (Int32, 1e-4 Da lattice — what ProteoWizard reads) and `MassHigh` (Int64, 1e-9 Da)
  — and `MassHigh` is what LabSolutions' own mzML exporter writes (Blind_P1_pos_012: the native
  archive now matches the export to 5.7e-14 instead of 5.0e-5). The scale is established once per
  file — a power of ten fitted over ≥1,000 points with `|MassHigh − Mass×R| ≤ R/2` on every one,
  monotone within each list — and the whole file stays on `Mass` otherwise; precision is never
  mixed inside a file. `MZPC_SHIMADZU_COARSE_MZ=1` restores the old behaviour. Measured on three
  LCMS-9030 runs (R = 100,000; profile points exactly on the coarse grid, centroids carrying the
  sub-lattice digits an interpolated apex has). Physically this is ~100× below the instrument's
  mass accuracy (isotope-spacing residual 9.045 → 9.026 mDa); it is done for fidelity to the
  vendor's stated value, and it costs archive size — the 1e-4 lattice made delta encoding cheap.
- **Shimadzu profile facet stored as an exact sqrt grid.** With `MassHigh` the profile axis is a
  flight-time lattice — `sqrt(m/z) = c0 + c1·k`, `c1` constant across the run (spread 3e-17), `c0`
  per spectrum — that the vendor rounds to 1e-9. It is now stored as `tof_index` (Int32) with
  per-spectrum `tof_c0`/`tof_c1` (the same per-spectrum sqrt contract mzPeakViewer already
  reconstructs), verified on every point to ≤ 1e-9 before a spectrum is gridded; a spectrum that
  does not fit (LabSolutions clamps the first/last sample of some MS2 scans to the scan-window
  bound) keeps its f64 m/z beside it — nothing is snapped. Centroids stay f64 delta. Measured:
  Blind_P1_pos_012 13,200/13,200 spectra gridded, worst reconstruction error 7.4e-10; HEK_PosOAD1
  2,092 gridded + 9 f64 fallbacks (bit-exact), worst 5.8e-10; reader round-trip exact on both.
  Archive sizes (coarse `Mass` → `MassHigh` f64 → grid): Blind 3,540,575 → 5,456,550 → 5,241,787 B;
  HEK 33,439,279 → 72,164,027 → 28,961,221 B — the grid undoes the size cost of `MassHigh` on the
  profile facet (HEK ends 13 % below the old coarse archive) while keeping the vendor-exact values.
  Viewer contract: the grid axis is authoritative whenever `tof_index` is present and resolvable —
  a gridded row's null-filled `mz` column reads back as zeros through mzpeakts, and mzPeakViewer
  (`engine/spectrum.ts`) no longer treats that as an m/z array.
- **Mixed layout families per entity are accepted** (project decision, 2026-09-02 — a deliberate
  deviation from the spec text). The writer's one-family-per-entity check is a warning, not an
  error: a point-layout grid facet beside chunked centroids is the canonical case, `--ims-chunked`
  on timsTOF no longer aborts, and readers that resolve the layout per source read such archives
  correctly.
- **Lattice detection extended to the 1e-9 scale** (with a ulp-relative tolerance), so both
  `MassHigh` data and LabSolutions mzML exports take the lossless delta route instead of lossy
  numpress-linear. On the Blind export that is −13 % (4,247,050 → 3,708,846 B) AND lossless.

## [0.9.2] — 2026-09-02

### Fixed

- **Shimadzu: the source-file SHA-1 was missing on large `.lcd` inputs.** The digest ran after the
  vendor reader had opened the file, and `Shimadzu.LabSolutions.IO` holds a byte-range lock for as
  long as the file is open (`os error 33`); the 55–63 MB files slipped through, the 2.8 GB DIA runs
  did not. The digest is now taken before the reader opens the file — as msconvert does — and
  seeds the `sourceFile` entry, so MS:1000569 is present on every single-file Shimadzu input.

- **`scan_settings_list[*].targets` violated the mzPeak 0.9 schema.** Each target was written as a
  bare JSON list of params; the schema (`scan_settings_list.json`, definition `target`) requires an
  object `{"parameters": [...]}`, and mzPeakValidator's `meta_scan_settings_valid` rejected every
  archive converted from an mzML with a `<scanSettings>` target list (e.g. the tiny pwiz fixture).
  Present in 0.9.0 and 0.9.1. Targets are now written as objects; the reader still accepts the old
  bare-list form so archives written by earlier versions open unchanged.

## [0.9.1] — 2026-09-02

### Fixed

- **Data-point counters in the Parquet footers were wrong in both layouts.** A `.mzpeak` could
  declare `chromatogram_data_point_count = 0` while holding thousands of rows. Two independent
  causes: `PointBuffers`' inherent `add_arrays` shadows the `ArrayBufferWriter` impl that did the
  counting, so enum dispatch landed on the inherent one and nothing incremented; and five chunked
  call sites passed `chunks.len()` — the number of chunk ROWS — as the point count. Counting now
  happens in the inherent methods, and the chunk sites pass `n_pts`. Verified on the tiny pwiz
  fixture (chromatograms 0 → 6, matching the stored rows) and on a 13,200-spectrum run
  (chromatograms 0 → 26,400; spectra now 216,742 points rather than 59,948 chunks), and pinned by
  `tests/footer_counts.rs`, which fails on the pre-fix code.

- **Shimadzu native lane: warn when a `.lcd` stores no profile signal.**
  *[Superseded — see 0.9.9: everything below is true only of `Shimadzu.LabSolutions.IO` 3.8.4.6016.
  Version 5.0.0.0, shipped by a current ProteoWizard, reads these files correctly; the msconvert
  cross-check was driving the same old DLL, and the LabSolutions mzML export is NOT the remedy.]*
  For those spectra the
  vendor API returns centroid intensities rotated against the m/z axis
  (`[s alien values] + truth[0:n−s]`, s ∈ 1..7, and the final peak dropped), which poisons TIC, BPI
  and base-peak m/z while leaving the archive perfectly self-consistent. Measured scope, against
  the LabSolutions mzML exports: files that carry profile signal are unaffected —
  `Blind_P1_pos_012` compares 13,200/13,200 spectra with all 216,742 centroid intensities
  bit-exact — while the centroid-only DIA files are affected throughout.

  The peaks are stored exactly as the vendor interface returned them: this converter's job is to
  store vendor data in a new format, not to correct or second-guess it, and msconvert stores the
  same bytes silently. What changes is that the archive is no longer produced *quietly* — a
  one-shot warning names the defect and points at the LabSolutions mzML export, whose exporter
  takes a different internal path and is exact.

  **Root cause: a defect in `Shimadzu.LabSolutions.IO` itself, not in this converter.** The vendor
  API's own `CentroidList[i]` carries the right `Mass` beside the wrong `Intensity` — for DIA scan
  2, `Mass = 1002162` (m/z 100.2162, exactly the oracle's first peak) with `Intensity = 12455`
  where the oracle has 68 — and the alien leading values are the spectrum's own header scalars
  (`BPInt = 45640` appears verbatim as the second "intensity"). The vendor's `CentroidList.Count`
  is itself short by one, which is where the clipped final peak comes from. It is not reachable
  through any API lever: `profileDesired=0`, centroid-only fetch, centroid-before-profile ordering
  and two independent decodes all return identical rotated data, and **msconvert, reading the same
  DLL, produces byte-identical corrupt output** — so `--via-msconvert` is not a workaround for
  these files. Files that carry profile signal are unaffected through every path. The only correct
  source for a profile-less `.lcd` is a LabSolutions mzML export, whose exporter takes a different
  internal path and is exact.

- **Shimadzu spectra were all typed `MS:1000294 "mass spectrum"`.** That parent term was added
  unconditionally and, because mzdata's `spectrum_type()` is a first-match lookup, it shadowed the
  writer's inference — so no Shimadzu spectrum ever carried `MS:1000579`/`MS:1000580` the way the
  mzML lane does. Removed; the writer now infers from MS level.

- **Shimadzu FFI boundary hardening.** The glue now rejects a fetch whose m/z and intensity arrays
  differ in length (Rust reads both with one length), and no longer pins empty arrays — every
  zero-length fetch keyed its pin on `(handle, null)`, so the second one overwrote the first and
  leaked both `GCHandle`s. On the Rust side the pin guard is armed before the return-code check, so
  a failed call cannot strand a pin.

- **Shimadzu native lane: MSn spectra had no precursor at all, and the one precursor field that
  did cross the ABI was the wrong number.** The lane now emits a precursor per MSn spectrum with
  isolation window, CID activation with collision energy, and a `precursor_id` naming the parent
  scan — 1,837 precursors for 1,837 MS2 spectra on `HEK_PosOAD1`, where the native lane previously
  wrote zero. The m/z is taken from the vendor's own selection record on the same fixed-point scale
  as the m/z axis (`AcqModeMz` where the vendor sets it, validated by DIA against the mzML lane's
  452.5 isolation target; `PrecursorMzList` otherwise). What it is NOT taken from: the scalar
  `GetSpectrumInfo` returns, which on `HEK_PosOAD1` scan 18 is 2241279 — that spectrum's own
  **base peak mass**, not its precursor. Through the old 1e-9 multiplier that reached archives as
  m/z 0.0022; msconvert reads the same field and publishes it as 2.24e07. Neither value is inside
  the instrument's 70–1250 range; the corrected output spans 202–1249 (median 367).

- **Shimadzu ABI: a runtime version handshake, because mixed binary/DLL pairs failed silently.**
  Each side asserted only its own struct size and exports resolve by name, so a new binary against
  a stale `ShimadzuGlue.dll` read uninitialised tail bytes as metadata, and a stale binary against
  a new DLL took a 40-byte out-param overrun — and the box updater ships the executable without the
  DLL, so that pairing is a real deployment. `ShimadzuAbiVersion()` is now resolved optionally
  (absent ⇒ version 1) and a mismatch aborts with a message naming the cause; the widened metadata
  arrives through a separate `SpectrumMetaV2` entry point rather than behind the old name, and both
  sides assert the shared field offsets rather than just the totals.

- **Shimadzu native lane now carries the metadata the mzML lane had and it lacked.** Precursors
  on every MSn spectrum (isolation target with half-width offsets from `QTransmissionWidthMz`, the
  selected ion, CID with collision energy, and the parent-scan link — 1,837/1,837 on
  `HEK_PosOAD1`); scan windows on every scan from the acquisition event's configured range
  (`GetMassRawRange`: 70–1250 on HEK, 50–700 on Blind, with every observed m/z inside); an
  instrument configuration stating only what the API states — `SystemName()` as MS:1000031,
  ESI when the spectra say so, and the quadrupole + TOF analysers implied by `DeviceID = MSID_QTFL`
  (no detector, no serial: the API exposes neither); and the source file's SHA-1 (MS:1000569),
  the same digest msconvert records, so the two lanes agree on provenance byte-for-byte. The
  digest is added wherever the converter has to synthesise the `sourceFile` entry itself — every
  single-file vendor input, and an mzML that declares no `sourceFileList` of its own — never for
  a `.d` directory, which has no single byte stream to digest. The
  glue ABI moved to version 3 behind a runtime handshake, so a stale DLL beside a new binary is a
  clean load error rather than a silently mis-read struct. Along the way: the value the lane had
  been treating as the precursor m/z was the base-peak mass, mis-scaled — fixed.

### Added

- **`tools/compare_lcd_native_mzml.py`** — peak-for-peak comparison of an archive against the
  vendor mzML export of the same run: per-spectrum peak count, ordered m/z within tolerance,
  bit-exact intensities, and rotation detection. Exits 2 rather than passing when no oracle exists,
  and `--baseline` replays the known defect against a preserved pre-fix archive. This is the gate
  the Shimadzu lane is released against; the earlier ad-hoc check compared profile data only and
  was never committed.

## [0.9.0] — 2026-09-01

### Changed

- **TDF lossy path (`--no-ims-compact`): mobility now comes from mzdata's own ModelType-2
  calibration — adopted as the default, deliberately.** Before the mzdata 0.66 bump this path
  carried timsrust's linear 1/K0 approximation (documented error ~0.03 Vs·s/cm² against the vendor
  model); mzdata 0.66.3 implemented the true `TimsCalibrationModel2` and applies it unconditionally
  (`im_enabled` is hard-coded true in its `CalibrationParameters::from_sql`), so the lossy path's mobility axis shifted
  by ≤0.0318 toward vendor truth. Measured on `SBA415(1) Try`: m/z and intensity byte-identical,
  mobility residuals vs the exact vendor model 4.2e-4 → 1.3e-4 (median). This entry records that
  shift as the intended default, not an accident of the dependency bump.

  Consequences: `--no-tims-recalibration` is **inert** on this path (it governs only the converter's
  own ModelType-2 recalibration in the default ims-compact reader) — its help text now says so and
  combining the two flags warns instead of silently doing nothing. The default ims-compact path is
  untouched: its mobility is computed by `tims_mobility.rs`, validated against the Bruker SDK on 68
  datasets. Lossy-path TDF archives written before and after mzdata 0.66 differ in their mobility
  axis; the corpus default is ims-compact, so no corpus reconvert is triggered.

- **Box conversion is S3-first and self-updating.** `box_convert.sh` accepts `s3://` sources
  (handed to the box as a presigned GET — bytes already in the corpus bucket never round-trip
  through the host) and `s3://` targets (PUT straight to the final key, host mirrors down), and
  brings the box's converter to the newest release tag before any job runs
  (`BOX_AUTOUPDATE`/`BOX_REQUIRE_VERSION`). Fixed alongside: a failed upload no longer reports
  SUCCESS, a cross-bucket `s3://` target is no longer discarded, and the INT/TERM trap now cleans
  up minted relay keys.

### Dependencies

- **mzdata `=0.65.5` → `=0.66.6`** (mirrored in `vendor/mzpeak_prototyping`; the pins must move
  together), plus 108 registry crates via `cargo update`. mzdata 0.66.0 split into sub-crates and
  added `ArrayType::IndexArray`, fixed with an explicit match arm. **MSRV 1.87 → 1.88** (`time`
  0.3.55 / `serde_with` 3.22 via mzdata 0.66).

### Fixed

- **PASEF/IMS mzML aborted with "expected Float32 but found LargeList(Float32)".** The chunked
  schema sampler can only learn field types from spectra that contain data, and its five fixed
  probe positions all landed on empty ramp slots (~80% of a PASEF mzML is `defaultArrayLength="0"`),
  so `build_chunked` fell back to layout-blind point-shaped defaults inside a chunked buffer and the
  first real spectrum panicked the writer. The five-point sample is now a fast path with a lazy
  forward scan for the first spectra that actually carry data. Corpus completeness 191/199 →
  **199/199 (100%)**; point counts round-trip exactly (2073 → 2073, 682 → 682).

- **The `--representation` inert-flag warning never actually printed.** It was emitted before
  `init_logging`, so `log::warn!` hit the uninitialized default logger and was silently dropped —
  from the day the warning was added. Found because the new `--no-tims-recalibration` +
  `--no-ims-compact` warning placed beside it stayed silent too. Both now fire after logger init;
  verified all fire/no-fire combinations.

- **Dual-representation archives mixed layout families, and readers could not see their centroids.**
  `spectra_data` and `spectra_peaks` are both `entity_type: spectrum`, and `docs/conformance.md:68`
  is explicit: "within an entity, all `array_index` entries share one layout family — either every
  entry is `point` or every entry is one of the `chunk_*` formats; the two **MUST NOT** be mixed".
  The v0.8.0 peaks-facet heuristic chose per facet, by whichever held more points, so archives came
  out `chunk` data + `point` peaks.

  **Correction to the first version of this entry:** it said such archives were "unreadable" and
  that mzPeakViewer could not reach their centroids. That is false, and was checked afterwards
  rather than before writing it. The centroid data is present and readable — verified three ways on
  `HEK_PosOAD1`: the vendored Rust reader (all 1,543,961 peaks), **mzpeakts, the viewer's own
  engine** (`altAvailable = true` on every spectrum, forced-centroid read returns peaks), and
  pyarrow directly. mzpeakts resolves the layout *per source*, so a mixed archive does not break it.
  The viewer symptom that prompted this was a separate, already-fixed viewer bug (mzPeakViewer
  `2c84ee3`, shipped in v0.9.1: parquet-wasm panicked on the second read of a facet over HTTP,
  naming these two Shimadzu files). The defect fixed here is **conformance**, which stands on its
  own: one `entity_type` must have one layout family, and an archive that breaks it is readable only
  by luck of implementation.

  The peaks facet now always takes the data facet's strategy, and `make_peaks_writer` **enforces**
  it — a mismatch is an error at write time, not an archive. Verified by reintroducing the v0.8.0
  behaviour and confirming the conversion fails.

  **Blast radius, corrected and much larger than first reported.** A 0-row facet still ships a full
  array index carrying its own prefix, so the mismatch is not confined to archives with both facets
  populated: **191 of 207** archives in `mzpeak-example-data` (92.3%) are mismatched. It predates
  the heuristic — before `6f0b39e` the peaks facet was `point` *always*, so anything chunked was
  mismatched. Truly dual-representation archives (≥1 spectrum with both counts) machine-wide: 16
  paths, 11 distinct, of which the 2 Shimadzu ones are fixed here and the rest were not written by
  this converter. `090701-LTQVelos-unittest-01` is **not** dual — it is mixed-*mode* (some spectra
  profile-only, some centroid-only, `both = 0`); the earlier entry mislabelled it.

  **Size impact on dual archives cuts both ways** — it depends on how large the centroid facet is,
  since chunking repays its per-chunk columns only on a big peak list:

  | archive | peaks | mixed (illegal) | matched | |
  |---|---:|---:|---:|---:|
  | `HEK_PosOAD1` | 1,543,961 | 35,018,382 | **33,392,223** | **−4.6%** |
  | `Blind_P1_pos_012` | 216,742 | 3,268,711 | **3,533,168** | **+8.1%** |
  | `090701-LTQVelos-unittest-01` | 16,047 | 1,419,533 | **1,464,868** | **+3.2%** |

  So roughly −5% to +8%, and not a win on balance. Conformance is the reason for the change, not
  size. Centroid-only runs are byte-for-byte unaffected and keep the full chunked-peaks win (Bruker
  microTOF −37%, Shimadzu `.lcd` −46%), since their data facet is chunked and the peaks facet simply
  follows.

  Corroborated by mzPeakViewer's own golden dual fixture (`packages/core/test/fixtures/dual.mzpeak`),
  which is `point`/`point` — family-consistent, as ours now are.

  **mzPeakValidator does not catch this** (it passes all three mixed archives); reported separately.

## [0.8.0] — 2026-08-25

### Fixed

- **Unknown signal continuity produced a self-contradictory archive, losing all the data.** The
  metadata side assumed profile — logging "assuming profile", writing `number_of_data_points`, and
  nulling `number_of_peaks` — while the writer routed the bytes to the PEAK facet. So `spectra_data`
  came out empty while the counts told a reader to look there, and the spec's count-driven read
  planning found nothing. Reproduced on a 600-spectrum mzML with the continuity cvParam stripped:
  **17,965 points in, 0 out** of a round-trip. Routing now follows the same profile assumption the
  counts already made, and the round-trip returns all 17,965.

  The same spectra also had `spectrum_representation` = null, which violates a MUST
  (`schema/table_rules.json` `spectrum_must`, requirement_level MUST, MS:1000525). Unknown now
  writes `MS:1000128`, consistent with the assumption made everywhere else. **mzPeakValidator did
  not flag either problem** — neither the missing MUST term nor the count/facet contradiction.

- **`--to mzml` aborted on any archive with a null-typed chromatogram.** The chromatogram visitor
  unwrapped `chromatogram_type` without the null guard its sibling spectrum-continuity visitor has,
  so one such row killed the process (`Option::unwrap` on `None`). The writer emits exactly such a
  row — `write_empty_chromatogram`'s placeholder, id `""`, type null — whenever a run ends up with
  no chromatograms, which meant **every Waters MRM archive crashed on export**. Guarded.

- **Non-indexed mzML silently loses its chromatograms.** mzdata can only enumerate an mzML's
  chromatograms from the EMBEDDED index: on a plain mzML `count_chromatograms()` reports 0 and
  `get_chromatogram_by_index(0)` returns `None` even with a populated `<chromatogramList>`, and
  `build_index()` does not recover them. A Thermo LTQ Velos mzML declaring `TIC` + three `SIM SIC`
  traces yielded **0 from source**; the two synthesized MS1 chromatograms masked it, so the three
  SIM SICs vanished without a word. This is an upstream limitation the converter cannot fix, so it
  now **warns**, naming the file and pointing at re-indexing. Indexed mzML (verified on a 300-
  chromatogram Agilent file) is unaffected and stays silent.

- **Waters: continuity read from the vendor, not assumed.** [src/waters.rs](src/waters.rs)
  hardcoded `SignalContinuity::Profile`, so every centroided MassLynx function was mislabelled and
  its peaks written to the profile facet — the same non-conformance as the Shimadzu defect above.
  `MassLynxRaw.dll` exports `isContinuum` (confirmed by reading the DLL's PE export table, alongside
  `getFunctionType`), so it is now bound and resolved once per FUNCTION, which is the granularity
  MassLynx stores it at. The binding is optional: an older DLL without the export keeps the previous
  behaviour and warns, rather than failing the conversion.

- **Bruker BAF: no longer silently drops a representation, and honours `--representation`.**
  `select_pair` fell back only from profile to line, so a row storing ONLY profile arrays returned
  the empty line pair and was written as an **empty spectrum labelled centroid** — data lost and
  mislabelled on the way out. It now falls back in both directions, reports `Unknown` when neither
  pair is readable instead of inventing a label, and takes its preference from `--representation`
  rather than a hardcoded `prefer_profile = false`. Emitting BOTH facets for a BAF row is still
  open: that needs the second pair read as a peak list.

- **`get_spectrum_by_id` could not see the peaks facet.** It called `get_spectrum_arrays`
  unconditionally, which reads only `spectra_data` — so a centroid-only archive returned an EMPTY
  spectrum by ID while the same spectrum read fine by index. Measured on a Bruker microTOF-Q2
  archive: **by-id 0 points, by-index 937**. It now delegates to the by-index path, which also picks
  up the loading preference and the per-spectrum TOF-grid reconstruction this branch never applied.
  Covered by `by_id_reads_the_peaks_facet_on_a_centroid_only_archive` (corpus-gated), verified to
  fail against the old code.

- **The peak writer no longer panics on a signal-free spectrum.** `mini_peak.rs` had
  `RefPeakDataLevel::Missing => unimplemented!()`. Empty spectra are legitimate (newer-timsTOF blank
  frames) and reach this writer whenever the metadata says peaks; it now records an empty entry.

- **Shimadzu `.lcd` spectra were labelled `profile` regardless of what they actually contained.**
  The glue's `Data()` computed a correct `centroid` flag; `SpectrumData` destructured it into a
  discard, and `Meta()` hardcoded `SignalContinuity = 0`. So `src/shimadzu.rs` labelled every
  spectrum profile, which routed centroid data into `spectra_data.parquet`, stamped `MS:1000128`,
  populated `number_of_data_points`, and left `number_of_peaks` null. mzPeak requires the opposite
  on all four counts for centroid data, so every native-lane Shimadzu archive written before this
  was **non-conformant**, not merely suboptimal. Continuity is now derived from which list the
  vendor API actually returned.

  Verified on `DIA_Hela_20ng` (21,500 spectra) before → after:

  | | before | after |
  |---|---|---|
  | `spectrum_representation` | `MS:1000128` × 21,500 | `MS:1000127` × 21,500 |
  | `number_of_peaks` | null × 21,500 | populated × 21,500 (279,686,550 points) |
  | `number_of_data_points` | populated × 21,500 | null × 21,500 |
  | signal facet | `spectra_data.parquet` | `spectra_peaks.parquet` (1.546 GB) |
  | mzPeakValidator 0.9.1 | — | **PASS, 0 errors, 0 warnings** |

### Added

- **The peaks facet can now use the chunked layout — 46% smaller on centroid data, losslessly.**
  Enabled per file by measurement on every format — see "chosen from the data" below.
  `MZPC_PEAKS_CHUNKED=1`/`=0` overrides either way.

  A centroid peak list is just a sorted m/z array, so it chunks exactly like profile signal. Without
  this the peaks facet is the point layout, where the spec requires values be stored as-is, so
  `point.mz` lands as PLAIN `f64`. Measured on the centroid-only Shimadzu archive, that one column
  was **82% of the file at 1.82× compression**, while `spectrum_index` beside it got 42.9× from
  `DELTA_BINARY_PACKED`.

  | | point layout | chunked peaks | |
  |---|---:|---:|---:|
  | `DIA_Hela_20ng` | 1,547,389,638 | **839,156,909** | −45.8% |
  | `DIA_Hela_100ng` | 1,554,759,745 | **857,062,254** | −44.9% |
  | `blank-centroid` (mzML, forced on) | 21,387,267 | **10,889,211** | −49.1% |

  **Lossless on `.lcd`**: the chunks carry `chunk_encoding = MS:1003089` (delta) with no numpress
  transform, and a round-trip over 2,584,247 points differs in **zero** m/z and **zero** intensity
  values, bit-for-bit. On mzML input the default strategy is numpress-linear instead, which is what
  the data facet already used there — measured at 0.0002 ppm max m/z deviation, intensities exact.
  mzPeakValidator 0.9.1 PASS, 0 errors, 0 warnings, on every archive above.

  **Why the chunked layout rather than just encoding m/z as a scaled integer in place:** the point
  layout requires values be stored as-is precisely so the page index stays meaningful, and it has
  nowhere to declare a transform — its array-index entries pin `transform: null`. A reader would
  have no way to learn the scale factor. The chunked layout carries exactly that declaration, and
  the emitted index shows it: `chunk_start`, `chunk_end`, `chunk_values`, `chunk_encoding`,
  `chunk_secondary`, plus a `chunk_transform` entry when a transform is used. Same compression,
  declared rather than implied.

  Two bugs fixed on the way in, both only reachable from the vendor lanes:

  - `ChunkBuffers` could chunk raw arrays only on the ims `tof` axis with an m/z boundary
    (`add_raw_mz_boundary`, gated to timsTOF). Ordinary centroid m/z arrays fell through to flat
    points. Added `add_raw_chunked` for the default m/z axis; the ims path is untouched.
  - The vendor lanes never sampled the **peak** facet schema — only the data facet — so a chunked
    peak facet panicked in `add_arrays` with `expected Float32 but found LargeList(Float32)`. The
    mzML lane escaped this because it calls `sample_array_types_for_peaks_from_spectrum_source`,
    which needs a `RandomAccessSpectrumSource` the vendor lanes do not have. Added
    `sample_array_types_for_peaks_from_spectra`, the iterator equivalent.

  Cost: conversion time went from ~80 s to ~200 s per file, since the m/z column is now encoded
  rather than dumped.

- **The reader now carries every representation a vendor stores for one spectrum, not just one.**
  When a scan has both, the profile goes to `spectra_data` and the centroid list rides along as a
  peak list in `spectra_peaks`, and the metadata row carries both counts — the shape the writer
  already supported (`writer/base.rs` "Writing both profile signal and peaks") but which no vendor
  lane ever produced, since all of them passed `None` for peaks.

- **`--representation both|profile|centroid`** (default `both`). `both` means "everything the source
  has" — a single-representation scan is normal and silent. An explicit `profile` / `centroid` on a
  file that stores only the other one warns once and writes what the file actually contains with its
  true label, rather than emitting an empty facet tagged as the absent representation. The flag is
  read only by the Shimadzu lane today; setting it elsewhere warns that it is inert.

- One-entry memo in the glue for `Api.Data`, since the reader asks for profile then centroid on the
  same scan — without it every spectrum cost two `GetMSSpectrumByScan` round-trips.

- `--representation` now reaches the `--to mzml` export path too. It previously did not: that path
  called `ShimadzuReader::open` rather than `open_with`, so `--representation profile` and
  `--representation centroid` produced byte-identical mzML. mzML carries one representation per
  spectrum, so the default `both` still collapses on export, but an explicit choice is now honoured.

- `tools/lcd_streams.py` — report whether a Shimadzu `.lcd` stores profile, centroid, or both, by
  reading the OLE2 stream sizes directly. No Windows, vendor DLL, or conversion needed.

- **mzML export of a dual spectrum no longer mislabels the data.** mzML holds one representation per
  spectrum. Under the faithful `both` default the reader hands the writer profile arrays *plus* a
  centroid peak list, and mzdata then serialises the typed peaks while taking continuity from the
  description — writing centroid data labelled `profile spectrum`. `.lcd → mzML` now collapses to
  the profile (less-processed) view up front, so the bytes and the label agree; an explicit
  `--representation centroid` still exports the peak lists. Because `Representation::Profile` falls
  back to whatever the file actually stores, a centroid-only `.lcd` still exports correctly-labelled
  centroids.

- **`mzPeak → mzML` says what it drops.** The reader's default preference is profile, so a
  dual-facet archive silently exported half its content. It now warns with the count
  (`2101/2101 spectra carry both a profile and a peak facet; …the peak lists are dropped`).
  Required making `ReaderMetadata::spectra` public so a caller can see the two facet counts.

- **Both chunk-encoding defaults are now chosen from the data, not the filename.** Two heuristics
  keyed on the file extension; both were measurably wrong, and both are replaced by a probe of ~6
  sample spectra spread across the run.

  *Which m/z chunk encoding.* `is_lcd()` decided delta-vs-numpress. But a Shimadzu `.lcd` read
  natively is on an exact 1e-4 lattice (residual 9.3e-10) where delta is ~3x smaller **and**
  bit-exact, while msconvert's mzML **of the same acquisition** is off that lattice (residual ~0.5)
  where delta is 1.6x **larger** than numpress. Same instrument, same run, opposite answers — the
  extension cannot decide it. `is_fixed_point_lattice()` now tests the values, requiring *every*
  sampled m/z to land on the grid rather than merely most.

  *Whether to chunk the peaks facet.* A blanket "always chunk" regresses profile-dominated runs: the
  per-chunk `chunk_start`/`chunk_end`/index columns are a fixed cost per chunk. On the peaks facet:

  | run | peaks facet | |
  |---|---|---|
  | Bruker microTOF-Q2 (centroid-only) | 38.0 MB -> 23.8 MB | **-37%** |
  | Shimadzu `.lcd` (centroid-only) | 1,547 MB -> 839 MB | **-46%** |
  | Thermo LTQ Velos (profile + peak sidecar) | 133 KB -> 178 KB | **+34%** |

  Which facet holds more points separates these cleanly on every file tested, so that is the rule.
  Across a seven-format sample the wins are kept (-12.4% Thermo FT-ICR, -37.1% Bruker microTOF) and
  every regression is gone (LTQ Velos, Waters, Agilent, Bruker CsI all unchanged). All PASS.

### Notes

- **The dual-facet path is now demonstrated on real data.** Of the four `.lcd` files available, two
  store BOTH representations and two store centroids only — settled at the container level rather
  than inferred from the reader. A `.lcd` is an OLE2 compound file carrying a symmetric pair of raw
  streams, and the unused one is present at ZERO length:

  | file | `QTFL RawData/Profile Data` | `QTFL RawData/Centroid Data` | stores |
  |---|---:|---:|---|
  | `Blind_P1_pos_012` | 48,503,000 B (87.4%) | 3,016,418 B (5.4%) | **profile + centroid** |
  | `HEK_PosOAD1` | 42,156,216 B (66.7%) | 18,511,430 B (29.3%) | **profile + centroid** |
  | `DIA_Hela_20ng` | **0 B** | 2,803,102,880 B (99.8%) | centroid only |
  | `DIA_Hela_100ng` | **0 B** | 2,828,715,992 B (99.8%) | centroid only |

  So the DIA runs were acquired with profile saving off — not a reader limitation. `tools/lcd_streams.py`
  reports this for any `.lcd` without Windows, the vendor DLL, or a conversion. Corroborated by
  enumerating all 1,280 types in `Shimadzu.LabSolutions.IO.IoModule` v3.8.4.6016: the only
  spectrum-level profile accessor is `MassSpectrumObject.ProfileList`, which is what the glue reads.

  Converting the two dual files writes both facets, every row carrying both counts:

  | | spectra | `spectra_data` | `spectra_peaks` | rows with both counts |
  |---|---:|---:|---:|---:|
  | `Blind_P1_pos_012` | 13,200 | 1,225,829 pts | 216,742 peaks | **13,200 / 13,200** |
  | `HEK_PosOAD1` | 2,101 | 11,119,571 pts | 1,543,961 peaks | **2,101 / 2,101** |

  Both PASS mzPeakValidator 0.9.1 with 0 errors and 0 warnings. The profile is genuinely dense
  (median m/z spacing 0.0044, ~6.3 points per peak, a third of them flanking zeros) and the centroid
  intensity is peak AREA rather than apex — centroid/Σprofile ≈ 0.86–0.93 versus centroid/apex ≈ 4.4–7.1.

- **The correctness fix initially cost 89% in size (818 MB → 1,547 MB), now recovered.** Chunked
  encoding was applied by `write_spectrum_binary_array_map` on the data facet only; the peaks facet
  stored flat points, with chunking gated to the ims/tof-grid path. Correctly routing this data to
  `spectra_peaks` therefore took it out of the encoding that produced the 0.7.10 win. Extending the
  chunked layout to the peaks facet (see Added) brings it to **839 MB** — within 3% of the old
  mislabelled archive, and losslessly.

  **This corrects the 0.7.10 entry below**, which described its 818 MB measurement as being on "the
  profile data the native `.lcd` lane reads". That data was centroid data mislabelled as profile.
  The delta-vs-numpress comparison itself stands — both were measured on the same bytes — but it no
  longer describes the output of the shipped default, because those bytes no longer travel through
  the chunked encoder.

- Found by two independent adversarial reviews (Codex, Kimi), both of which confirmed the diagnosis
  line-by-line and independently identified the same systemic pattern: **every** vendor lane passes
  `None` for peaks, `src/waters.rs` hardcodes `Profile` while its own glue already computes
  `IsContinuum`, `src/bruker_baf.rs` has `prefer_profile` pinned to `false` with no flag reaching it,
  and the `--tof-grid` lanes deliberately overwrite continuity to steer data into a facet. Codex also
  caught a real bug in the first draft of this change (an explicit `profile` request on a
  centroid-only file emitted an empty centroid-labelled spectrum), fixed before this entry.

## [0.7.10] — 2026-08-22

### Changed

- **Shimadzu `.lcd` now defaults to lossless delta m/z chunking instead of numpress-linear.**
  This vendor stores m/z as scaled integers (fixed-point, 1e-4), so consecutive values are
  near-constant deltas, whose byte patterns zstd compresses far better than numpress-linear's
  floating-point prediction residual. Measured on two QTOF DIA runs (21,500 and 22,113 spectra):

  | | archive | time | m/z fidelity |
  |---|---:|---:|---|
  | numpress-linear (old default) | 1,125 MB | 102 s | off the vendor lattice by up to 3.8e-3 |
  | **delta (new default)** | **818 MB** | **92 s** | **on the lattice to 3.7e-9** |

  **Smaller (−27.3%), faster, and exact** — numpress was losing on all three. The loss it introduced
  is ~1 ppb, far below any instrument's mass accuracy, so archives already written are not
  scientifically compromised; they are simply 27% larger than they needed to be.

  Numpress fidelity is **data-dependent** — it is exact on the centroid mzML export of the same
  acquisition (verified: 279,707,903 points, zero difference) and lossy on the profile data the native
  `.lcd` lane reads. So this is defaulted per vendor rather than globally. `--no-numpress` continues
  to work everywhere and is now a no-op for `.lcd`.

  **Correction (2026-08-22):** the original wording of this entry said the delta path uses
  `DELTA_BINARY_PACKED`. It does not. `null_delta_encode` is generic over `Float` and emits a
  **Float64** array (`vendor/mzpeak_prototyping/src/filter.rs:799`), and `DELTA_BINARY_PACKED` is
  assigned only to columns whose name ends in `_index`
  (`vendor/mzpeak_prototyping/src/writer/base.rs:1369`). The m/z delta column is Float64 stored PLAIN
  and compressed by zstd. The measured 27.3% win is unaffected — only the stated mechanism was wrong.
  Found by two independent adversarial reviews (Codex and Kimi), which flagged it separately with the
  same citations.

  Also measured and rejected: chunk width is already optimal at the default 50 Th (5 Th costs +15%,
  200 Th costs more too), `--layout point` is +38%, and `--zstd-level 19` buys a further 1.6% for
  2.1× the runtime — worth it for archival, not for bulk conversion.

## [0.7.9] — 2026-08-22

### Added

- **`MZPC_TOF_GRID_PPM`** overrides the TOF-grid reconstruction tolerance (default 5 ppm). Whether a
  vendor's m/z lies on a flight-time lattice is a property of the *data*, not of this code, so the
  bound needs to be adjustable to measure a candidate before committing to it. The lane is
  bounded-lossy by construction and this number IS the bound, so anything above the instrument's own
  mass accuracy is not defensible.
- **`MZPC_TOF_GRID_C1`** forces the sqrt-space grid step instead of inferring it.

  `base_step` infers the step from the spacing between *adjacent* points, which is the detector step
  only for dense profile data. A vendor that peak-detects and then rounds m/z presents sparse points
  whose spacing is orders of magnitude coarser than the lattice they actually lie on — so the fit
  "succeeds" onto a grid far too coarse and the error is pure quantization, not misfit. Measured on a
  Shimadzu QTOF DIA run: the inferred grid mapped **490,646 distinct m/z onto 42,817 indices** with
  **72.8 ppm** error, while forcing `c1 = 1.2e-6` (the step that resolves that vendor's 1e-4 m/z
  quantum at the top of its range) gives **0.12 ppm max, 0.024 ppm median**, with `k ≤ 26,023,743` —
  comfortably Int32.

  The principled choice is `c1 = quantum / (2·sqrt(mz_max))`. Deriving it automatically from the data
  is the obvious follow-up; this exposes the knob so the effect can be measured first.

### Note

  Conversion fidelity for the mzML → mzPeak path was verified exhaustively on Shimadzu QTOF DIA data:
  **21,500 spectra and 279,707,903 points compared against the source mzML with zero difference** in
  m/z, intensity, retention time, precursor m/z, spectrum id, MS level and peak counts — including
  through chunked storage and numpress-linear m/z.

## [0.7.8] — 2026-08-20

### Fixed

- **The native Shimadzu `.lcd` lane now works — it never had.** Three defects, each fatal on its own,
  none of which could surface as more than "0 spectra" or a bare HRESULT:
  - **`Api.Open` was overloaded.** The exported `[UnmanagedCallersOnly] Open(ushort*, ushort*)` sat
    beside an internal `Open(string, string)` in the same class, and the Rust host resolves exports
    **by name** through reflection. The lookup was ambiguous, so every conversion died at startup
    with `AmbiguousMatchException` (`0x8000211D`) before touching the file.
  - **CoreCLR was initialized per reader-open.** `hostfxr` refuses a second
    `initialize_for_runtime_config` in one process (`0x80008081`), so `-v` — which opens the reader
    for the inspection report and again for the conversion — could never convert. The delegate loader
    is now a process-wide singleton.
  - **Reflected calls passed boxed `int` where the vendor API declares `short`, `uint` or an enum.**
    `Invoke` demands exact value types, so the scan-count path and its probe fallback both threw
    `ArgumentException` into bare `catch` blocks and reported 0 spectra for *every* file. Arguments
    are now coerced to each method's declared parameter types, which also absorbs the signature drift
    between LabSolutions releases.
- **The m/z axis was wrong by 500×.** `MASSNUMBER_UNIT` is not exposed by the vendor assembly at all
  (verified by dumping every static field mentioning UNIT/MASS/SCALE — none), so the reflection
  lookup always fell through to a guessed `20.0`. Pinned to `10000` (masses as integers with four
  decimals), established against a msconvert conversion of the same file: raw 700000–12500000 against
  m/z 70–1250, exactly 10000 on both bounds.

### Added

- `MZPC_SHIMADZU_DEBUG=1` traces scan-count discovery and mass-unit resolution to stderr. Both failed
  silently before, which is why broken glue looked like an unsupported `.lcd` variant.

### Verification

  `MTBLS5861/HEK_PosOAD1.lcd` (LCMS-9030 QTOF) converted natively on the Windows box: **2,101
  spectra, MS1+MS2, m/z 70–1250, RT 0–16.99 min** — identical to msconvert on all four. Point-for-point
  over 16,075 points: **intensities bit-identical**, m/z within **7.9e-4 (< 2 ppm)**. msconvert
  additionally pads each profile spectrum with two zero-intensity points at the scan-window bounds;
  the native lane emits only real vendor points.

  Note for `REMOVED.md`: MTBLS432's *native* failure was attributed to an unsupported `.lcd` variant,
  but that error was `0x8000211D` — the overload bug above, which hit every file. Its msconvert
  failure (`E_UNSUPPORTEDFILE`) was genuine, so the removal stands, but that file is worth retrying.

## [0.7.7] — 2026-08-12

### Fixed

- **The corpus harness's `--box` phase crashed on an undefined name.** `run_box()` referenced
  `box_recipes`, which does not exist in its scope, so `--box` died with a `NameError` the moment it
  had any unit to defer — after the host pass had run, and before a single unit reached the
  workstation. The recipes are now threaded through as a parameter, which also fixes what the name
  was reaching for: a box-built archive uses its descriptor's own `convert.flags`, so it matches the
  recipe a host-built one would use (an SDRF demonstrator keeps `--sdrf` and its embedded
  `sample_metadata/sdrf.tsv`). `--no-vendor` remains the fallback only where no flags are described.

### Note

  Completeness is measured against the **descriptors** (`data/<tile>/<id>/<id>.yaml`), not a walk of
  the tree — the corpus publishes one representative per multi-run deposit. The harness falls back to
  the walk when PyYAML is unavailable, which inflates the denominator; run it with an interpreter
  that has PyYAML. Corpus at this release: **201/201 described archives current (100.0%)**, all
  passing mzPeakValidator 0.9.16.

## [0.7.6] — 2026-08-11

### Fixed

- **Non-finite values were written into numeric metadata columns instead of `null`.** Two paths:
  - **`lowest_observed_mz` was `+inf` on empty spectra.** A min over an empty peak list folds to
    `f64::INFINITY`, and the `> 0.0` guard meant to write null for empty spectra let it through
    because `inf > 0.0` is true. **546 empty centroid spectra across 4 reference archives** carried
    `+inf` while `highest_observed_mz` on the same rows was null — the two bounds disagreeing about
    how to express "absent", and poisoning any reader computing a file-level m/z range by
    aggregation. Both bounds now require a finite positive value.
  - **`ion_mobility_value` was `NaN`.** An Agilent 6560 DTIMS mzML in the corpus declares
    `MS:1002476 ion mobility drift time` with `value="nan"` on all 982 scans (the real drift times
    were lost upstream, before this converter ever saw the file). We propagated the NaN verbatim, so
    readers gating on `isnull()` saw 982 present-but-unusable values. Non-finite mobility is now
    `null`, and `ion_mobility_type` is only declared when a usable value exists — a declared mobility
    dimension with nothing in it makes a reader draw an empty axis.

  Found by an adversarial review of a downstream viewer's bug report; the `+inf` case was in neither
  the report nor my own triage.

## [0.7.5] — 2026-08-11

### Fixed

- **A blank profile spectrum was stored with zero points.** An all-zero intensity array satisfies the
  zero-run skip condition at *every* index, so the whole spectrum was discarded: its m/z extent was
  erased and, because the reader gates on `count > 0`, it read back with no profile at all. The first
  and last points are now kept — the same boundary zeros the filter preserves around any other run.
  Verified: a 10-point all-zero profile scan now stores 2 points and round-trips with its extent
  (m/z 200.00–200.09) intact.
- **Random access to an empty spectrum aborted the process.** `PointDataReader::slice_to_arrays_of`
  called `panic!("Could not find start and end in binary search")` when the binary search found no
  span — which is exactly what an empty spectrum looks like. Under this crate's `panic = "abort"`
  profile that terminates the host on an ordinary read, and newer timsTOF (5.1.x) emits precisely
  such frames, which this build converts. It now returns the empty array map callers already handle.
  Verified end to end on a point-layout archive containing two zero-length spectra.
- **Ion mobility was declared as a column but written as an empty list.** The chunk schema is fixed
  by sampling a few spectra; a secondary array whose decoded width differs from the sampled one
  (Waters and Agilent ion mobility arrives as f64 where the sampler declared f32) hashed to a
  different `BufferName`, missed the schema lookup, and was spilled into `auxiliary_arrays`. The
  declared column then sat EMPTY beside a full intensity list — a parallel-length violation, with the
  mobility reachable only as an opaque blob. **4,136 chunk rows across 18 corpus archives.** The
  other float widths are now aliased onto the schema's field. Verified: mobility 0 → 468,914 points,
  exactly matching intensity, with no auxiliary spill.

## [0.7.4] — 2026-08-10

### Fixed

- **mzPeak→mzML dropped every source chromatogram.** `filter_mzpeak_to_mzml` never read the
  archive's chromatogram facet, so the export carried only the writer's synthesized TIC/base-peak
  summary. On a 300-chromatogram SIM/SRM run, **299 quantitative traces vanished** on export while
  sitting intact in `chromatograms_data.parquet` — any MRM/SRM/SIM experiment round-tripped through
  mzPeak lost its quantitation. The convert lane has always carried them across; this lane never did.
  Verified: 2 → 301 chromatograms, ids identical to a direct mzdata export, 2,017,054 chromatogram
  points compared with zero mismatches. *(This corrects an earlier report in this session that said
  the defect was not reproducible — that check only saw the synthesized TIC/BPC.)*
- **A collision energy of `0.0 eV` was fabricated on every MS2 whose source declared none.**
  `Activation::energy` is a plain f32 defaulting to `0.0`, and the writer appended `MS:1000045` from
  it unconditionally — asserting a measured value that was never measured, indistinguishable from a
  real one. It is now emitted only when non-zero, matching how `peak_intensity` and
  `ion_injection_time` already treat absent-vs-zero. Verified: a source declaring 35.0 eV keeps
  `35.0` with its `UO:0000266` unit; the same file with its CE params stripped now yields none
  (previously 21 fabricated `0.0 eV`).
- **A chunk sitting at coordinate zero was silently dropped.** `decode_arrow` opened with
  `if start == 0.0 && end == 0.0 { return 0 }`, standing in for "this chunk row is absent" — but the
  bounds were read past their null mask, so a null bound and a real bound of `0.0` were
  indistinguishable. TOF bin 0 occurs in real timsTOF data (`min(tof) == 0` on the reference DDA
  run), so a chunk whose only point sits there decoded to nothing while its intensity and mobility
  arrays kept their entries: one point silently lost plus a length desync. Absence now comes from the
  null mask. Reachable with a small `--chunk-size` (measured: exactly one point recovered on a
  0.01 Th run, 993,975 → 993,976); the default 50 Th is unaffected and byte-identical (354,690 peaks
  compared, zero differences).

## [0.7.3] — 2026-08-10

### Removed

- **`--tof-delta` (per-scan TOF delta encoding) is gone, and archives that used it are rejected.**
  The writer stored per-scan deltas, but no reader — ours or the reference one — ever cumulatively
  summed them, so every TOF bin after the first in a mobility scan decoded as a tiny bin and squared
  to a nonsense m/z. Its unit test only checked a hypothetical inverse in isolation and never
  exercised the real reader, which is why round-trip checks passed. The flag, the
  `mzpeak:tof_delta_reset` marker, and the `per-scan-delta` `tof_encoding` label are all removed; the
  archive layout writes absolute bins. Reading a `.mzpeak` whose index still declares
  `tof_encoding: per-scan-delta` (anything written by ≤ 0.7.2 with the flag on) now **fails with a
  reconvert-from-`.d` message** rather than emitting silently wrong masses. No file in the reference
  corpus is affected — all ims archives there are `absolute`.

### Fixed

- **Refuse to write the output over the input.** `-o` pointing back at the source (via any path
  spelling, a symlink, or a hardlink) truncated it while the conversion was still reading — with
  `--force` this destroyed a 120 MB archive and then failed, leaving nothing. Identity is compared by
  device+inode on Unix and by canonicalized path elsewhere.
- **The filter now removes secondary metadata rows for dropped spectra.** On the v0.7 split layout,
  `classify_facet` fell through to a schema guess and copied `spectra_metadata_scans` /
  `_precursors` / `_selected_ions` wholesale, so an `--ms-level` filter left orphaned rows pointing at
  `source_index` values no longer present. Classification is now driven by the index's
  `entity_type`/`data_kind`, with the pre-0.7 schema guess retained as the fallback.
- **Portability:** the in-place guard no longer breaks the `x86_64-pc-windows-msvc` build.
- **Every `--ims-chunked` archive was unreadable.** A single-point chunk stores an empty
  chunk-values list (the start point lives in `chunk_start`), and the reader fed a hard-coded empty
  **Float64** array into the decoder for that case — pushing an `f64` into the `Int32` `tof`
  accumulator and panicking with `DataTypeSizeMismatch`. Single-point chunks are not exotic: 105 of
  415 chunks at the default 50 Th width. The placeholder now takes the main axis's own dtype.
  Verified by decoding 354,690 peaks bit-identically against the archive layout, plus a pathological
  0.01 Th run with 389,345 single-point chunks. Default (non-chunked) output is unaffected.
- **DDA-PASEF precursors now carry their parent survey frame.** `precursor_id` / `precursor_index`
  were null on every row (0 of 232,203 on the reference run), so an MS2 could not be traced to the
  MS1 it was selected from. `Precursors.Parent` is now emitted as `frame=<Id>`, which the writer
  resolves into `precursor_index` — 232,203 of 232,203 populated.
- **DDA precursor mobility uses the true fractional scan position.** We recorded the isolation
  window's integer scan midpoint instead of `Precursors.ScanNumber`, a systematic error of up to a
  full scan (747 vs 747.519 on frame 2 of the reference run, 2.8e-4 in 1/K0). dia-PASEF has no such
  value and still uses the window midpoint.
- **The truncated-source cross-check now covers the TOF-grid and `--to mzml` lanes**, which could
  previously write a silently short output with exit code 0. A refused conversion also removes its
  partial `.tmp` / output rather than leaving it beside the intended one.
- **The filter fails loudly on a malformed index instead of guessing.** An unknown spectrum
  `data_kind` used to fall through and be copied unfiltered (leaving orphans); a `source_index`-keyed
  facet whose entity the index does not identify, or an entry whose `entity_type` contradicts the
  member name, is now an error. The primary metadata member is read from the index rather than
  assumed to be `spectra_metadata.parquet`.
- **Chromatogram signal was being written into the metadata facet as an opaque blob.** The spectrum
  chunking strategy was passed through to chromatograms, producing a `chunk` struct with no
  `chunk_start`/`chunk_end` columns; the chunk builder then saw an empty main axis, wrote **0 time
  and 0 intensity points** into `chromatograms_data.parquet`, and spilled the whole intensity array
  into an uncompressed `auxiliary_arrays` blob in `chromatograms_metadata.parquet` — losing the time
  axis outright. The writer's own guard was logging `BUG: signal array IntensityArray is being
  spilled`. **99 of 330 reference-corpus archives are affected and need reconversion.** Chromatograms
  now always use the point layout (a chromatogram is a few thousand points; chunking bought nothing).
  Verified: TIC/BPC restored to 3,574 points each with a correct 0.008–20.019 min time range, and a
  300-chromatogram SRM file round-trips 1,011,900 points with zero spilled arrays.
- **Filter flags on a raw input were silently ignored.** `mzpeak-convert run.mzML --ms-level 2
  --rt 5-6` wrote the complete 3,574-spectrum archive and exited 0 — `--rt` / `--ms-level` / `--mz` /
  `--drop-aux` are implemented only on the mzPeak-input lane. They are now a hard error naming the
  convert-then-filter sequence instead of quietly producing an unfiltered result.
- **`--no-ims-compact` on a Bruker `.d` failed outright** with "Is a directory (os error 21)": the
  Latin-1 transcode and param-group sanitize workarounds are XML-file-only and were applied to the
  directory. `convert_to_mzml` had always gated them on `is_file()`; this lane did not. The same gap
  hit the ims-compact decompress fallback.
- **`--ims-chunked` scan/range queries mis-attributed points.** The scan decoder's single-point-chunk
  branch recovered the point but never extended the entity-index accumulator, leaving it one short
  per single-point chunk — a length mismatch at assembly, or points attributed to the wrong spectrum
  if that validation were bypassed. (Found by review; the per-spectrum decoder was unaffected, which
  is why the round-trip check passed.)
- **`--bruker-sdk` help and manual claimed it "implies f64 m/z".** On a TDF `.d` it writes the
  integer-TOF ims-compact layout like the native path; f64 needs `--no-ims-compact` as well.
- **Manual §9 still described `--ims-chunked` bounds as m/z min/max**; they hold main-axis TOF values.
- **Filtering no longer leaves dangling parent references.** With the new precursor linkage in place,
  an `--ms-level 2` filter drops exactly the survey spectra the precursors point at, so all 289
  precursor and selected-ion rows on the reference run kept a `precursor_id` / `precursor_index`
  naming a spectrum no longer in the archive — breaking the conformance MUST that every non-null
  foreign key resolves. Those columns are now nulled when the parent does not survive (survivors keep
  their original `index`, so no remapping is needed). Verified: 0 dangling refs, 0 orphans in every
  facet.
- **Filtering a pre-0.7 packed archive silently attached the wrong precursors.** Its `spectrum` /
  `scan` / `precursor` / `selected_ion` columns are parallel but independently packed — precursor
  slot *j* holds the *j*-th precursor in the run, not the precursor of spectrum *j* — so masking rows
  by `spectrum.index` keeps the wrong slots. Measured on a real 4,880-spectrum packed archive built
  with v0.6.0: `--ms-level 2` left 3,904 MS2 spectra of which **782 lost their precursor entirely and
  3,082 got someone else's — only 40 were correct**, with no warning. Spectrum filtering on that
  layout is now refused with a reconvert message (matching the mzPeak→mzML lane, which already
  refused it); a pure aux drop/inject still works, since it copies facets verbatim.
- **The `--bruker-sdk` lane wrote every MS2 frame with no precursor at all.** It never set
  `descr.precursor`, so the lane that exists specifically for files the native reader cannot decode
  silently dropped the entire precursor facet. Both lanes now share one `build_precursors`, with the
  SDK lane using the vendor's own `tims_scannum_to_oneoverk0` for the mobility. *(Compiles here but
  runtime-unverified — the SDK lane needs Windows/Linux and the timsdata library.)*
- **`cv_list` declared a psi-ms version that does not resolve.** It claimed `4.1.248` behind a
  versioned OBO purl that 404s for every release. CURIEs actually resolve against the CV bundled in
  the mzdata we link, which is `4.1.249`; the declaration now states that version behind a tagged
  URL that returns 200.
- **A zero-byte vendor marker misrouted the input to the wrong reader.** `is_tdf_dir` / `is_tsf_dir` /
  `is_baf_dir` tested only that `analysis.tdf` / `.tsf` / `.baf` *existed*. Real corpora carry
  zero-byte stubs from partial downloads or archive extraction: an Agilent `.d` with a 0-byte
  `analysis.tdf` beside its `AcqData/` was sent to the Bruker TDF lane and died with "no such table:
  GlobalMetadata", so its real format was never attempted. 7 of 358 corpus units failed this way;
  they now report their actual format correctly.
- **Corpus-gated tests had silently rotted.** All four pinned corpus paths that no longer exist and
  looked up signal columns at the schema root, where the v0.7 layout nests them inside the
  `point`/`chunk` struct — so they failed for reasons unrelated to the code. Fixtures are now located
  by search (missing ⇒ skip, not fail) and column checks flatten the struct. Three
  machine-specific absolute scratch paths were also removed from the committed source.

### Known issues

- **Layout-family purity conflicts with the split peaks/profiles layout** (see
  `mzPeak-spec-issue-layout-family-purity.md`). The reference writer routes chunked profile arrays to
  `spectra_data.parquet` and point-format centroids to `spectra_peaks.parquet`, both
  `entity_type: spectrum`, which the conformance MUST forbids. 140 of 330 corpus archives declare two
  families; 6 have both populated with real data. Raised with the specification rather than patched
  unilaterally, since the reference layout design and the rule disagree.

## [0.7.2] — 2026-08-04

### Changed

- **Vendored `mzpeak_prototyping` `474a7c2` → `589d6e3`.** `column_mapping.path` is now a
  dot-delimited string rather than an array of segments, matching the array index and the
  specification's normative form. Also brings upstream's layout-aware cache load, its own chunk
  dispatch in `get_spectrum_peaks_for`, and split (threaded) point queries.

### Fixed

- **Absent values are written as `null`, not `0.0`.** `peak_intensity` and `ion_injection_time` were
  0.0 on backends that do not report them (dia-PASEF has no `Precursors` table; neither timsTOF nor
  imzML records an injection time), which asserted a measured zero and round-tripped into literal
  `peak intensity = 0` cvParams. Real values are untouched.
- **The `time` column is now mapped** (`MS:1000016`, `UO:0000031`), so its minute unit — a MUST in
  `docs/schemas/spectra.md` — is discoverable from the index.

### Known

- `isolation_window_target` remains float32 against metadata-tables.md's "prefer 64-bit doubles".
  Widening it would imply precision we do not have: mzdata's `IsolationWindow.target` is itself f32,
  so the f64 TDF value is downcast before reaching the writer. Needs an upstream mzdata change.
- `--ims-chunked` still declares a `point` array index on its empty `spectra_data` facet beside the
  chunked peaks facet, against the new layout-family purity rule in `conformance.md`. The index is
  emitted at writer construction, before row counts are known, so suppressing it needs restructuring.

## [0.7.1] — 2026-07-28

### Fixed

- **Truncated XML sources no longer produce a silently partial archive.** An imzML whose `.ibd`
  sidecar was an incomplete download converted to a structurally valid archive containing 4,550 of
  its 34,840 spectra, with exit code 0 and nothing naming the loss. mzML/imzML conversions now compare
  the written spectrum count against the source's own `<spectrumList count=>` and abort without
  writing when they differ. Skipped when `MZPC_MAX_SPECTRA` caps the run, and for non-XML formats,
  which declare no authoritative count.

### Added

- **`tools/corpus_reconvert.py`** — idempotent raw→mzPeak harness for the example-data corpus.
  Currency is judged from the archive (zip opens, split-facet marker present, `.built` stamp matches
  the converter version) rather than timestamps, so re-running converges instead of redoing work.
  `--box` sends host-unsupported vendor formats to the flash workstation, verifying and if necessary
  rebuilding its converter first — the box had no version guard, so it could silently convert with a
  stale binary. Reports completeness, host-unconvertible units, stale pre-0.7.0 archives, and dates
  the set by its oldest member.

## [0.7.0] — 2026-07-23

### Changed — BREAKING: split-facet metadata, bare column names

Re-vendors `mzpeak_prototyping` from upstream `d0fdb0b` → `474a7c2`, adopting the metadata-storage
refactor the reference implementation made to track the specification's revised metadata-table model
(HUPO-PSI/mzPeak-specification `e7f3447`).

- **Metadata facets are now separate Parquet files** joined by `source_index` —
  `spectra_metadata_scans/_precursors/_selected_ions` and the chromatogram equivalents — instead of
  nested struct columns in one packed table.
- **Columns use bare names** (`ms_level`, not `MS_1000511_ms_level`), with the CV binding carried in
  the index's `column_mapping`, which the converter now emits.
- **`data_kind`** uses the new controlled values (`data_arrays`, `scans`, `precursors`,
  `selected_ions`), written as `data_arrays` with a `data arrays` read alias.
- **Reading pre-0.7.0 packed archives is no longer supported** — upstream removed that path. Such
  files now fail with a clear message telling you to reconvert, rather than panicking deep in the
  reader. The mzPeak→mzPeak **filter still reads both layouts**, so existing archives stay filterable
  until the corpus is reconverted.

### Fixed

- **`MS:1003901` / `MS:1003902` were swapped** in the vendored copy (`MS:1003901` is zero-intensity
  trimming, `MS:1003902` the interpolation variant). Upstream has it right; this corrects reading
  spec-conformant third-party files.
- **Chromatogram `scan_polarity`** wrote `0`, which is not a legal value (`1`, `-1` or null).
- **Chromatogram `chromatogram_type`** wrote the abstract parent `MS:1000626`; it now carries the
  real children `MS:1000235` (TIC) / `MS:1000628` (base peak).
- The spectrum-metadata RAM spool is dropped as **obsolete, not regressed** — it existed because the
  packed metadata entry could only open at finish, and each facet now has its own streaming writer.

### Dependencies

- **mzdata 0.65.4 → 0.65.5**; `serde_arrow` stays at 0.14.2 / arrow-59. Incoming upstream code was
  ported from arrow 57 to our arrow 59 pin.

## [0.6.0] — 2026-07-22

### Added — timsTOF MS2 precursors and isolation windows

- **Precursor information is now extracted from the TDF.** It was previously discarded entirely:
  `precursor` and `selected_ion` were null for every spectrum, including all MS2, which made DDA and
  dia-PASEF output unusable for identification. A TDF MS2 frame is a full TIMS ramp and the
  quadrupole retunes during it, so one frame carries N isolation windows over disjoint mobility
  ranges (~1.6 per frame for DDA-PASEF, 5.0 for dia-PASEF). mzML has nowhere to put the mobility
  dimension so mzdata splits these into N spectra; mzPeak does, so the frame stays whole and carries
  N precursors. The two acquisition modes are stored in completely different tables and a file has
  only one set, so the loader probes `sqlite_master` rather than assuming. Verified against ground
  truth: 23,818 precursor rows vs 23,818 TDF windows (DDA), 15,977 vs 15,977 (dia-PASEF).

### Fixed — more conformance with mzPeak-specification HEAD (`9e61e32`)

- **`--ims-chunked` archives read back as empty spectra.** `PeakMetadata::from_metadata` hardcoded
  the Point index variant regardless of the facet's actual layout, and `get_spectrum_peaks_for` had
  no chunk branch. Both now select on the facet's own array-index prefix. Verified: the same input
  converted archive-vs-chunked decodes to identical content — 18/18 spectra agree on the m/z
  multiset and on (m/z, intensity) pairs, differing only in ordering.
- **Per-scan TOF delta encoding is now opt-in (`--tof-delta`), default off.** The point layout
  requires values be stored as-is so the Parquet page index stays meaningful, and delta encoding
  defeats that. Retained as a flag because it is genuinely useful (~3% smaller) and is a proposed
  spec change; the help text says plainly that it is non-conformant.
- **`--ims-chunked` chunk bounds** now hold the first/last value of the main axis (TOF bins), matching
  the declared `MS:1000786` / `UO:0000189`, and the delta **start point is excluded** from
  `chunk_values` as the chunked layout requires.
- **A dangling instrument-configuration foreign key** — `run.default_instrument_id` and every
  `scan.instrument_configuration_ref` pointed at configuration 0 while the list was empty. The model,
  serial and TOF analyzer are now promoted from the `.d`'s GlobalMetadata. The ion source and detector
  are deliberately not guessed from Bruker's opaque `InstrumentSourceType` code.
- **`run.start_time`** is filled from the vendor acquisition timestamp.

### Fixed — no operator paths in archives or the repository

- Archives embedded the operator's filesystem twice: the verbatim command line as the "conversion
  options" param, and an absolute `file://` directory as the source file's `location`. Conversion
  options now keep the flags but reduce path-shaped arguments to basenames, and `location` records
  the bare `file://` authority — the source is already identified by `name`.
- 26 hardcoded `/Users/...` paths in tracked files (test constants and the two corpus manifests) are
  gone; the corpus root resolves through `MZPEAK_CORPUS`, defaulting under `$HOME`.
- `.gitignore` now covers `tools/box.env*`, so a `.bak` of the credentials file cannot be staged.

### Changed — dependency pins

- **arrow / parquet 57.0.0 → 59.1.0**, **mzdata 0.65.2 → 0.65.4**, **thermorawfilereader 0.7.0 →
  0.7.2** (forced by mzdata 0.65.4). `timsrust` (0.4.1) and `rusqlite` (0.31) stay put — mzdata pins
  both transitively, so 0.6.3 / 0.40.1 are unreachable until mzdata moves. Output is unchanged:
  parallel vs serial encoding stays byte-identical and the reconstructed peak fingerprint over
  74,162,464 peaks matches the arrow-57 value exactly.

### Fixed — conformance with mzPeak-specification HEAD (`9e61e32`)

An adversarial review against the specification found these; all are verified against real output.

- **`--ims-chunked` output was undecodable.** Every array-index entry carried `transform: null` and
  no coefficients, so the TOF→m/z model lived only in the non-standard `ims_calibration` block. A
  reader resolving transforms through the array index — as `docs/conformance.md` requires — could not
  reach m/z at all. The transform CURIE and its `[a, b]` parameters are now declared on the chunk
  axis, matching the archive path. Chunk payloads are unchanged.
- **Empty dia-PASEF frames were written as MS1.** They are `MsMsType=8` (MS2) in the TDF; the
  empty-frame path had no MS level to report and a downstream `.max(1)` clamp turned that into a
  fabricated MS1. MS level now comes from `Frames.MsMsType`.
- **Scan polarity was dropped for timsTOF** although `Frames.Polarity` carries it.
- **`MS_1000559_spectrum_type` read `MS:1000294` for every spectrum**, including all MS2, because a
  valueless per-spectrum param outranked the MS-level-derived value. Now correctly `MS:1000579` /
  `MS:1000580`.
- **The `MS_1000294_mass_spectrum` Boolean column asserted `false` on every mass spectrum.** Removed
  from all six writer paths; the corrected `spectrum_type` column already satisfies the
  `spectrum_must` placement rule it was added for.

### Fixed — duplicate spectrum ids on timsTOF runs containing empty frames

- **Empty TDF frames were given the *previous* frame's spectrum id.** The empty-frame fast path
  (`NumPeaks=0`, where timsrust can't decode the header-only blob) filled `RawFrame.index` with the
  0-based loop position, while timsrust reports the **1-based** TDF frame `Id` for every other frame
  — so an empty frame at position *p* was written as `frame=p` instead of `frame=p+1`. On a 41,175
  frame run with 32 empty frames this produced **26 duplicate ids**.
- Duplicate ids collapse the reader's `id_index`, which sizes the per-spectrum metadata vectors by
  the *unique* id count and then indexes them by the `index` column — so any full-metadata read
  (notably `-o out.mzML`) **panicked** with `index out of bounds`.
- Peak data was never affected (ids are metadata only); the fix is id-only and leaves the encoded
  peaks byte-for-byte identical. **Files converted before this fix keep the duplicate ids and should
  be reconverted** if they contain empty frames.

## [0.5.1] — 2026-07-17

### Added — filter a mzPeak straight to a searchable mzML

- **`mzpeak-convert IN.mzpeak --rt A-B --ms-level N -o OUT.mzML`** now writes a **real mzML** of the
  kept spectra (previously the filter only wrote mzPeak; a `.mzML`/`--to mzml` request silently
  produced a mislabeled mzPeak archive). The sync `MzPeakReader` decodes every buffer transform —
  including the timsTOF `tof → m/z` — so the mzML carries real m/z (verified 99.4–1292 on a timsTOF
  slice, not raw tof bins) and MS² **precursors survive**. Unblocks "slice a run to a narrow RT
  window, then hand the small mzML to Sage/MSFragger". Two-pass (metadata sweep → decode survivors);
  ion-mobility is flattened (one m/z+intensity spectrum per frame — mzML has no place for it) and
  vendor/aux facets are dropped (they don't map to mzML).

### Fixed

- **`--no-vendor` is now honored on the filter path** — it strips the embedded vendor side-files
  (`vendor/*`, incl. the multi-GB timsTOF `linespectra`/`analysis.tdf` blobs) from the output, same as
  `--drop-aux 'vendor*'`. Previously ignored, so a small RT slice still carried the whole-run vendor
  blob (reported: a 1,126-spectrum slice was 4.9 GB).

## [0.5.0] — 2026-07-09

### Added — mzPeak → mzPeak filtering (Phase 1 + 2)

- A `.mzpeak` input is now detected and routed to a **filter/repack** path (`src/filter.rs`) — no new
  subcommand; `mzpeak-convert in.mzpeak -o out.mzpeak …` just works. `report_inspect` also summarizes
  a `.mzpeak` (members + spectrum/chromatogram counts).
- **Spectrum-level filters** (surgical, index-stable — spectra are never renumbered):
  - `--rt MIN-MAX` — keep spectra whose `spectrum.time` is in range.
  - `--ms-level N` (repeatable / comma-list) — keep only the given MS level(s).
  Every per-spectrum facet (metadata, peaks/data, and vendor per-spectrum facets like
  `vendor_scan_trailers`/`_wide`) is filtered to the same survivor set; peak values are row-selected,
  never re-computed, so per-scan/per-chunk delta chains stay intact. Facet handling is
  schema-registry-driven and **errors** on an unrecognized per-spectrum facet rather than emitting an
  inconsistent file. Chromatograms are truncated to the RT window (point layout exact;
  numpress-chunked at chunk granularity). `ims_calibration` and other run-global blocks are preserved;
  index counts are refreshed and a `metadata.filter` provenance block is written. Dropped precursors
  leave a one-line warning (fragments are kept).
- **Aux remove/inject:** `--drop-aux '<glob>'` (repeatable) removes matching ZIP members and updates
  `index.files`; `--aux/--image/--sdrf` inject side-files into an existing archive.
- Verified content-preserving on real files (Thermo 8-facet incl. MS1+MS2+precursors+vendor trailers;
  timsTOF point facet, 74.2 M peaks) with 0 cross-facet inconsistencies across no-op/RT/MS-level/aux.

### Fixed — timsTOF retention time (enables `--rt` on timsTOF)

- The native ims-compact path now records each frame's **retention time** in `spectrum.time` (read from
  the TDF `Frames.Time`, seconds → minutes to match the mzML/Thermo convention). Previously
  `spectrum.time` was 0 for every frame, which made `--rt` a no-op on timsTOF. Verified exact
  (`spectrum.time == Frames.Time/60`), monotonic with frame index, and applied to both the archive and
  `--ims-chunked` layouts. Peak data is unchanged (metadata-only). (The opt-in `--bruker-sdk` path is
  not yet updated.)

### Known limitations

- **`--mz` (m/z-range filtering) is not yet implemented** (Phase 3) — it errors clearly.
- A no-op repack is **not byte-identical** — facets are decoded and re-encoded (zstd + best-effort
  encodings); peak content is preserved exactly.

## [0.4.15] — 2026-07-08

### Changed — multi-core parallel peak encoding (≈9× faster timsTOF conversion)

- **Parallel row-group encode for the peak facet** (`spectra_peaks.parquet`). timsTOF conversion was
  measured to be **~97 % encode+zstd-bound in a single writer thread** (parallel frame decode was
  already hidden at ~1.4 s); the Arrow column encode + zstd is now spread across a bounded worker
  pool using parquet's low-level `ArrowColumnWriter` API, while a single collector appends row groups
  in `spectrum_index` order. **Output is byte-identical** to the serial writer (verified sha256 on
  507 M- and 636 M-point files, independent of thread count), so page-pruning and determinism are
  preserved.
  - **Measured speedups (16-core machine):** g99123 1.5 GB archive **23.1 s → 2.5 s (9.2×)**; HeLa
    diaPASEF 60SPD 1.8 GB **33.6 s → 3.5 s (9.6×)**; `--ims-chunked` g99123 **26.4 s → 4.4 s (6.0×)**.
    Both layouts flip from encode-bound to decode-bound — decode (already parallel) is now the floor.
  - **Auto-detects cores** via `available_parallelism()` (no configuration needed). Override with
    `MZPC_ENCODE_THREADS` (or `RAYON_NUM_THREADS`); disable with `MZPC_PARALLEL_ENCODE=0` (serial
    path retained verbatim). In-flight memory is bounded **by bytes** (default `max(256 MB,
    threads×48 MB)`, override `MZPC_ENCODE_INFLIGHT_BYTES`), so memory stays flat as cores scale.
  - Encrypted facets fall back to the serial path.

### Added — instrumentation & corpus-tooling

- **`MZPC_TIMING=1`** prints a per-conversion decode-vs-encode split (`decode busy` / `encode+zstd
  busy` / total, plus detected threads and in-flight budget) for the timsTOF pipeline — the basis for
  the bottleneck diagnosis above.
- **Box tooling:** per-stage box timings (`conv_s`/`msconv_s`/`dl_s`/`up_s`/`raw_bytes`, optional
  `BENCH_TSV`); the size-bench msconvert is gated behind `MZPC_BENCH_MZML=1` (was unconditional,
  doubling `--via-msconvert` work); `--jobs` defaults to 1 with a disk-safety clamp
  (`MZPC_ALLOW_PARALLEL=1` to override) so concurrent multi-GB msconvert intermediates can't fill the
  box disk.

### Notes

- zstd stays at the ims default (L5) — on the archive layout the size is level-insensitive from L1–L5
  on most files, and encode is no longer the bottleneck, so lowering it is unnecessary.
- The serial `convert_file` path (Thermo `.raw` / msconvert-mzML re-read / SCIEX/Waters glue) writes
  the standard data facet, not the peak facet, and is unaffected by this change — parallelizing it is
  future work.

## [0.4.14] — 2026-07-07

### Added — timsTOF `--ims-chunked` (opt-in, m/z-prunable layout for fast slicing)

- **New `--ims-chunked`** (Bruker timsTOF ims-compact only, **OFF BY DEFAULT**) writes peaks in a
  **chunked integer-TOF layout**: each frame's peaks are split into true m/z bins (default 50 Th,
  override with `--chunk-size` in Th), and every chunk records its m/z min/max (`chunk_start`/
  `chunk_end`) as Parquet columns with page statistics, so the m/z axis becomes page-prunable. XIC /
  m/z-slice queries touch only the overlapping chunks (~2–4 % of the peaks) — a measured sweep on
  MSV000099123 ran **~20–30× faster** than the archive layout. TOF is delta-encoded within each chunk
  (cumulative-sum to reconstruct, lossless); the block carries `tof_encoding = m/z-chunked`,
  `chunk_bounds = mz`, and `chunk_width_th`.
- **The default is unchanged — the "archive" layout** (flat per-scan-delta table) stays the default for
  timsTOF: maximum compression and fast whole-spectrum access. `--ims-chunked` is a separate,
  mutually-exclusive opt-in; without it, output is byte-identical to 0.4.13.

### Fixed

- **`BYTE_STREAM_SPLIT` now applies to the chunked layout's nested value columns.** The writer matched
  the leaf names `intensity`/`tof` only, so the chunked `chunk.intensity.list.item` /
  `chunk.tof_chunk_values.list.item` columns silently fell back to dictionary encoding. Restoring BSS
  cuts the chunked size overhead sharply (MSV000099123: **+19 % → +1.9 %** vs the archive layout;
  chunked lands at ~parity with archive and **0.86× the vendor `.d`**). No effect on the default or any
  other layout/format.
- **`ims_calibration.tof_encoding` is now truthful** — emits `per-scan-delta` (default), `absolute`
  (`--no-tof-delta` / SDK path), or `m/z-chunked` (`--ims-chunked`), replacing a hard-coded `"absolute"`
  that mislabeled the default delta output.

### Notes

- Losslessness verified independently (pyarrow reconstruction, not the writer's own check) across the
  reference timsTOF + HeLa diaPASEF sets: ≥1.2 billion peaks, 0 mismatches on tof/intensity/mobility/
  spectrum_index.
- Whole-spectrum random access equals the archive layout once chunk row groups are sized finely; the
  shipped default (8192 chunks/row group) is coarse on very large files — set `MZPC_ROW_GROUP_ROWS` to
  tune, or use the archive layout for whole-spectrum-heavy workloads. Points-based auto-sizing is planned.

## [0.4.13] — 2026-07-06

### Released to main — per-scan delta TOF is the default

- Merges the per-scan delta TOF encoding (0.4.12) into `main`: for timsTOF ims-compact conversion the
  integer TOF axis is stored as per-scan deltas by default (byte-split; lossless — a reader cumulative-
  sums within each mobility scan, keyed on `mzpeak:tof_delta_reset=scan`). ~15% smaller, 0.91× the
  vendor `.d` on the reference diaPASEF run. Use **`--no-tof-delta`** for absolute bins (1.02×) when the
  reader does not understand the delta layer.
- Verified on merge: 27 unit + 3 contract tests green; e2e confirmed default = delta (marker present),
  `--no-tof-delta` = absolute (marker absent), non-TDF conversion unaffected.

## [0.4.12] — 2026-07-06

### Changed — timsTOF ims-compact: per-scan delta TOF is now the default

- **The integer TOF (m/z) axis is now stored as per-scan deltas by default** (the first peak of each
  mobility scan is the absolute bin, the rest are increments), byte-split + zstd. ~15% smaller than
  absolute bins; on the reference diaPASEF run (PXD017703 HeLa 60 SPD) the file is **1682 MB = 0.91× the
  vendor `.d`** — below the raw vendor file. Lossless: a reader reconstructs the absolute TOF by
  cumulative-summing within each mobility scan. Round-trip verified end-to-end (291,531 peaks
  reconstructed exactly, 98.6% via accumulated deltas).
- **New `--no-tof-delta`** stores absolute TOF bins instead (byte-split; 1892 MB = 1.02× the `.d`).
  Replaces the earlier experimental opt-in `--frame-compact-ims` flag with an opt-out.
- The native/SDK `tof` column now uses `BYTE_STREAM_SPLIT` (was delta-packing) in both modes.
- **Reader compatibility:** delta files carry `mzpeak:tof_delta_reset=scan` per spectrum; a reader MUST
  cumulative-sum the `tof` column within each mobility-scan run before applying the m/z model, and access
  is per-frame rather than per-point. Use `--no-tof-delta` for readers that don't understand the delta
  layer.

## [0.4.11] — 2026-07-04

### Added — native Agilent profile `.d` → mzML (all platforms)

- **`--to mzml` now reads Agilent *profile* `.d` with the pure-Rust reader**, so a native
  vendor→mzML conversion works off Windows without msconvert (previously the mzML lane guarded
  Agilent `.d` out on non-Windows → `--via-msconvert`). Each `MSProfile.bin` flight-time bin is mapped
  to m/z with the per-scan calibration, applying MassHunter's polynomial refinement when present (the
  same math the mzPeak grid lane gates against), and emitted as profile spectra.
- **Graceful fallback:** if the reader can't model a `.d` (e.g. the 6560 DTIMS / flat-`MSScan.xsd`
  ion-mobility variant, which has no `SpectrumParamsType`), the lane logs a diagnostic and falls
  through to the typed *"…use `--via-msconvert`"* guidance instead of surfacing a raw schema-parse
  error — no crash, no partial output. (Native support for that IM variant is a separate follow-up.)

## [0.4.10] — 2026-07-04

### Fixed — `--to mzml` on directory-based vendor formats

- **Bruker TDF `.d` → mzML no longer crashes with `EISDIR` (os error 21).** The `--to mzml` lane
  applied the mzML/imzML XML preprocessing (Latin-1 transcode + empty-param-group sanitize)
  unconditionally, and those steps `read()` the input path as a file — which fails on a `.d`
  *directory* before the reader is ever reached. The preprocessing is now gated on a file input, so a
  `.d` goes straight to `open_path`, which reads Bruker TDF directly (verified: `test.d` → 919
  spectra). As a side effect, any unhandled directory input now fails with a clear "unknown format"
  error instead of a bare `EISDIR`.

## [0.4.9] — 2026-07-03

### Fixed — mzML output correctness (adversarial review of the `--to mzml` path)

- **Chromatograms are no longer dropped.** The initial `--to mzml` lane wrote only spectra, so a
  chromatogram-only SRM/MRM mzML converted to an EMPTY file (all 720 SRM traces lost) and any
  source TIC/SIM was discarded. The lane now passes the source's chromatograms through (collected
  before the spectrum pass, since iterating spectra can leave the reader past the chromatogramList),
  dropping only source TIC/base-peak because the mzML writer emits its own spectrum-derived TIC +
  base-peak summary. raw→mzML and raw→mzPeak now carry the same chromatograms (verified: sciex-qtrap
  SRM 722↔722, Agilent IM-QTOF 2↔2, timsTOF TSF 4819 spectra + 2 chromatograms).
- **Zero-spectra crash fixed.** A chromatogram-only input hit `Attempted to transition from Run to
  Run` in the mzML writer; the spectrumList is now opened explicitly so chromatograms have a valid
  state to follow.
- **Correct spectrum count + metadata.** `set_spectrum_count` is set (the `spectrumList` count
  attribute was 0), and the native-reader lane now fills run/source-file metadata (`fixup_run_metadata`)
  instead of emitting a metadata-less mzML.
- **`--via-msconvert --to mzml` surfaces msconvert's stderr** on failure (unknown-instrument /
  unsupported-format), matching the mzPeak `convert_via_msconvert` path.
- Peak data is bit-exact between raw→mzPeak and raw→mzML (m/z & intensity diff = 0).

## [0.4.8] — 2026-07-03

### Added — mzML output (`--to mzml`)

- **The converter can now write plain mzML as well as mzPeak.** Output format is chosen by the `-o`
  extension (`.mzML` → mzML, else mzPeak) or forced with **`--to mzpeak|mzml`**. The mzML lane
  bypasses every mzPeak-specific encoder and streams the read spectra through the mzdata writer, so
  it works for every format the tool reads — mzML/imzML, Thermo `.raw`, Bruker TDF/TSF/BAF, and the
  Windows-native vendor readers (SciEX/Waters/Agilent/Shimadzu) — making it a cross-platform
  vendor→mzML converter. `--via-msconvert --to mzml` runs msconvert straight to the output mzML.
  Verified round-trip (spectrum count + exact m/z) on a real Agilent IM-QTOF mzML.

## [0.4.7] — 2026-07-03

### Added — native Shimadzu `.lcd` reader (Windows, no msconvert) — glue only, hosting UNVERIFIED

- **`glue/shimadzu/` + `src/shimadzu.rs`** — a native Shimadzu LabSolutions `.lcd` reader that
  drives the vendor `Shimadzu.LabSolutions.IO` managed API in-process (the same DLL ProteoWizard's
  `Reader_Shimadzu` wraps), so `.lcd` can convert **without** shelling out to `msconvert`. Mirrors
  the SciEX/Agilent pattern: a net8.0 C# glue reaches the vendor API purely by runtime reflection
  (`Assembly.LoadFrom` from `MZPC_PWIZ_DIR`), and the Rust side hosts CoreCLR via `netcorehost`.
  Wired into `is_lcd()` detection, `convert_shimadzu()`, inspect, and the off-Windows guard.
- **The vendor DLL is never shipped.** No compile-time reference, no bundling; loaded at runtime
  from an existing ProteoWizard install. `.gitignore` now excludes every EULA-restricted vendor
  assembly by name and `glue/**/*.dll` as a hard backstop.
- **⚠️ Status: the glue is verified correct (type + all `[UnmanagedCallersOnly]` exports load in a
  net8 host), but the shared `netcorehost` hosting path is UNVERIFIED end-to-end** — resolving the
  first export currently fails with hostfxr `0x8000211D`, a foundation-level issue affecting all
  four `.NET`-glue vendors (SciEX/Waters/Agilent/Shimadzu, all previously untested), not the
  Shimadzu logic. Until that's resolved, convert Shimadzu `.lcd` via `--via-msconvert` (9030-class;
  the legacy IT-TOF `.lcd` is unsupported by ProteoWizard itself).

## [0.4.6] — 2026-07-02

### Fixed — duplicate `intensity array` column blanked the spectrum view

- **One column per logical array (`spectra_peaks` and all facets).** The schema
  sampler could emit a second `intensity array` column at the source precision
  (an `intensity_f64` beside the primary f32 `intensity`, both reusing
  `array_name: "intensity array"`). Written centroid peaks only filled the f32
  primary, leaving the f64 twin 100% null; a reader resolving arrays by
  `array_name` without honoring `buffer_priority` clobbered the real data with
  the null column, rendering MS2 spectra as a flat line at intensity 0
  (`sdrf-examples/PXD011799`). The writer now **coalesces columns by
  `(array_accession, buffer_format)`** so a facet holds at most one column per
  logical array — while leaving a chunked array's distinct-format component
  columns (`chunk_start`/`chunk_end`/`chunk_values`/`chunk_transform`) intact.
- **Precision coercion at the write boundary.** A source encoding a logical
  array at a different precision than its one canonical column is now cast into
  that column (lossless widening for m/z; the format's convention precision for
  intensity) instead of failing record-batch assembly — this also fixes a
  pre-existing `--layout point --no-chromatograms` Float64/Float32 write clash.
- **Invariant guard** (`debug_assert`) that no facet carries two columns with
  the same `(array_accession, buffer_format)`, plus a finish-time backstop that
  prunes any all-null column duplicating a populated sibling's `array_name`.
- Verified byte-identical output on 12 real datasets across 8 vendors (only the
  one twin-affected file changes: `PXD000001`, twin removed, data preserved,
  +0.14 %).

### Fixed — SCIEX `--via-msconvert` (v0.4.5 tip)

- **`--ignoreUnknownInstrumentError`** is passed to the spawned `msconvert`, so
  newer SCIEX acquisitions (ZenoTOF 7600, newer TripleTOF) whose instrument
  model ProteoWizard doesn't recognize convert instead of writing no mzML.
- The spawned `msconvert`'s stdout+stderr are captured and their tail surfaced
  in the failure message, so a `--via-msconvert` error is self-diagnosing.

## [0.3.1] — 2026-06-27

### Added — docs & CI

- **`docs/PLATFORM_SUPPORT.md`** — authoritative per-platform vendor-format
  support matrix (format × OS, reader mechanism, runtime requirement), the
  why-the-split rationale, the four `.NET` glue executables + their env vars,
  and the CI-coverage summary. Linked from the README.
- **macOS CI** — `ci.yml`'s `build-test` is now a `[ubuntu, macos]` matrix;
  each builds that platform's `mzpeak-convert`, runs the tests, and
  smoke-converts the committed fixture. Linux-only deps and the Bruker-SDK
  e2e are gated on the runner OS.
- **Glue-executable verification (Windows CI)** — after the C# glue build,
  `windows.yml` asserts all five produced artifacts exist (`mzpeak-convert.exe`,
  the net48 `AgilentGlueHost.exe`, and the three net8 glue DLLs).

## [0.3.0] — 2026-06-27

### Fixed — validator spec-compliance (mzpeak-0.9 profile)

- **Array-index `unit` is always a CURIE.** Arrays arriving with `Unit::Unknown`
  (mzML intensity, the integer `tof_index` grid column, ion-mobility / charge columns)
  get a conventional fallback unit (intensity → `MS:1000131`, tof_index → `UO:0000189`,
  1/K0 → `MS:1002814`, drift time → ms, charge → `UO:0000186`) instead of an empty /
  `null` unit, in both the Parquet field-metadata and the JSON index. `buffer_priority`
  is now omitted when absent rather than serialized as `null`.
- **Mandatory CV terms injected** where the source omits them: a child of `data
  transformation` (`MS:1000530`) per processing method, `data file content`
  (`MS:1000294`) in `file_description`, `software` (`MS:1000799`), `instrument model`
  (`MS:1000031`), `detector type` (`MS:1000026`) — only when the entry declares no CV
  term, so no duplicate / "too-many" violations.
- **`tof_calibration.lossless`** (`"tof_index"`) is now written on the SciEX-sqrt grid
  path too (it was only on the TSF / Agilent builders).
- Net effect: the example corpus validates **0 errors / 0 warnings** (was 126 FAIL).

### Changed — Agilent native moved out-of-process (.NET Framework 4.8)

- MHDAC's `OpenDataFile` internally calls `Delegate.BeginInvoke`, permanently
  unsupported on .NET Core / 5+. The Agilent native reader is therefore **re-hosted as
  a standalone net48 EXE** (`AgilentGlueHost.exe`, built from `glue/agilent/` via
  `Microsoft.NETFramework.ReferenceAssemblies` so it cross-builds with the dotnet SDK).
  `src/agilent.rs` spawns it per `.d` and reads back a little-endian binary file,
  replacing the in-process `netcorehost` / `UnmanagedCallersOnly` FFI. The host writes
  its output atomically (`.part` + rename); the Rust reader bound-checks declared
  sizes against the on-disk file.

### Added — no-S3 box conversion tooling

- `tools/box_convert_scp.sh` + `box_local_convert.ps1` — convert vendor formats on a
  Windows box via **direct SCP** (raw up, `.mzpeak` back), no S3 round-trip, with ssh
  keepalive for large transfers.
- `tools/box_url_convert.ps1` — the box pulls the raw **straight from its public source**
  (PRIDE / MassIVE) into a local cache (atomic `.part` download), converts, and the
  caller retrieves the result; `-Names` handles sources whose filename is in the query
  string (e.g. MassIVE `DownloadResultFile`).

### Added — data features

- **FILE-DIRECT Agilent Q-TOF *profile* reader** (`--agilent-grid`, off by default;
  pure Rust, no MHDAC/msconvert). Reads the integer flight-time grid straight from
  `AcqData/MSProfile.bin` (0x90-RLE + LZF decoders, MSScan.xsd/.bin parser,
  MSMassCal.bin / DefaultMassCal.xml calibration) and stores `tof_index` (Int32,
  delta-packed) + integer intensity + per-spectrum `tof_c0`/`tof_c1`/
  `tof_calibration_id` and a per-`CalibrationID` polynomial in the `tof_calibration`
  index block. Reconstructs MassHunter m/z exactly (`t = base + (c0+c1·k)/coeff`,
  `m/z = (coeff·(t−base))² − poly(clip(t,left,right))`). Measured on a real profile
  `.d` (MTBLS1334): **0.141× the vendor `.d`, 0.225× the msconvert lane**, m/z lossless
  to 7.8e-10 ppm, integer intensities exact. Only dispatched when `MSProfile.bin` is
  non-empty (centroid-only `.d` fall through unchanged).
- **TIC + base-peak chromatograms synthesized from MS1** (on by default;
  `--no-chromatograms` / `no_chromatograms` to disable), across every convert path.
- **UV/PDA spectra carried** into a dedicated `wavelength_spectra` facet (Waters /
  Agilent mzML and any wavelength-bearing input); no longer dropped or mislabeled
  as mass spectra.
- **Registered TOF→m/z transform** on the ims-compact `tof` column: the column
  metadata carries the transform CURIE + `[a, b]` coefficients (`transform_params`)
  so readers reconstruct `m/z = (a + b·tof)²` generically (ims_calibration kept too).
  Provisional CURIE pending the PSI term.
- **Native Agilent IM-MS (MIDAC) reader** — Windows-only scaffold, compile-verified
  (untested at runtime; needs MIDAC DLLs + IM-MS data). An Agilent `.d` with ion
  mobility routes to MIDAC, else MHDAC.
- **Bruker timsdata SDK reader (`--bruker-sdk`)** — an opt-in parallel path that reads
  TDF *and* TSF `.d` through Bruker's official `timsdata` library (vendor index→m/z
  calibration; per-peak 1/K0 mobility for TDF), emitting the same `MultiLayerSpectrum`
  structures as the default pure-Rust readers. Windows/Linux only (no macOS SDK);
  loads `timsdata.dll`/`libtimsdata.so` via `TIMSDATA_LIB_DIR`. Implies f64 m/z (not
  ims-compact). BAF is unaffected — it uses the separate `baf2sql` library. Pure
  decode/mapping logic is unit-tested; CI runs a real `.d` e2e when the SDK is
  provisioned on the runner.

### Changed — dependencies

- **mzdata `0.64.1` → `0.65.2`** — pulls upstream TDF/ion-mobility correctness fixes
  (`process_3d_slice` per-frame peak inflation; ion-mobility off-by-one labeling) that
  affect the standard `--no-ims-compact` TDF path. No arrow/parquet/mzpeaks churn.

### Changed — single-command CLI (breaking)

- The tool is now **one command** — `mzpeak-convert <input> [-o <output>] [options]`.
  The `convert`, `inspect`, `ims-compact`, `tof-grid-probe`, and `tof-grid`
  subcommands are removed.
  - **No `--output`** → nothing is written; the input is inspected and a report
    is printed (the former `inspect`).
  - **`-v`** prints that inspection report *and* still converts.
  - **ims-compact** is now an option, **on by default for Bruker timsTOF (TDF)**;
    disable with `--no-ims-compact`. The standalone bare-Parquet encoder is gone.
  - `tof-grid`/`tof-grid-probe` (a measured no-go research spike) are removed.
- **`--config` is now a general configuration file** holding *any* overridable
  option (not just vendor side-file policy). Precedence: CLI flag > config > default.
- **Removed `--verify`** (round-trip count check). Fidelity/conformance checking is
  out of the converter's scope.
- **Vendor-SDK readers are on by default per platform.** The Agilent (MHDAC), SciEX
  (Clearcore2), and Bruker BAF (libbaf2sql_c) readers now compile in automatically
  where the vendor libraries exist (Windows for all three; Linux also for BAF) —
  the `bruker_sdk`/`agilent`/`sciex` cargo features are gone. They load the vendor
  DLLs at runtime; macOS builds none. Inputs with no native reader on the platform
  exit 3 (use `--via-msconvert`).
- SQLite is compiled from source (`rusqlite` `bundled`) — self-contained build on
  all platforms (no system libsqlite3).

### Added

- Windows CI: builds default + all vendor-SDK features, the C# glues, smoke-converts,
  and (separately) installs ProteoWizard from TeamCity to exercise `--via-msconvert`.

## [0.2.0] — 2026-06-21

### Changed

- **Removed the built-in conformance validation** (`validate` subcommand and
  `convert --validate`). Validation is delegated to the independent
  `mzpeak-validate` tool; `--verify` (round-trip fidelity) stays. Exit codes are
  now `0`/`1`/`3` (the old `5` is gone). **Breaking** for anyone scripting the
  `validate` subcommand.
- Documentation now states prominently that the mzPeak format is still in the
  HUPO-PSI specification process (draft v0.9) and this converter is a technical
  demonstrator, not a production tool. Added references to mzpeak.org, the
  HUPO-PSI/mzPeak-specification repo, and the in-browser viewer at mzpeak.org/view.

### Added

- Bare `ims-compact` encoder now streams one frame at a time (constant memory)
  with an independent streaming lossless re-read.
- Unsupported vendor inputs now exit `3` (typed `UnsupportedVendor` error).

### Fixed

- Collapsed three byte-identical `convert_*` writer bodies into one shared path.
- Guard the archive ims-compact TOF cast against i32 overflow.
- Agilent glue export used a non-blittable `char*` across the FFI boundary
  (would mis-marshal on Windows); switched to `ushort*` like the SciEX glue.
- `gen_sbom.py` null-root crash + legacy `/` SPDX normalization; sweep-script id
  sanitization.

## [0.1.0] — 2026-06-21

First public release.

### Added

- **`convert`** — unified conversion to mzPeak (HUPO-PSI v0.9) for:
  - mzML / `.mzML.gz`
  - imzML (imaging coordinate columns + IMS CV promoted)
  - Bruker `.d` **TDF** (timsTOF) with ion mobility preserved
  - Bruker `.d` **TSF** (MALDI/line spectra; ported rusqlite + zstd reader)
  - Thermo `.raw` (via a self-hosted .NET runtime) with a verbatim
    `vendor_scan_trailers` facet (+ wide + status-log)
- **Signal layout** options: `chunked` (numpress-linear default, or lossless
  delta via `--no-numpress`) and `point`; configurable `--chunk-size`,
  `--zstd-level`.
- **`--ims-compact`** (Bruker TDF) — store the lossless native integer-`tof`
  signal in `spectra_peaks` (+ `ims_calibration` in the index) instead of f64
  m/z; ~50 % smaller, bit-exact TOF grid. Standalone **`ims-compact`**
  subcommand encodes a bare Parquet and streams one frame at a time (constant
  memory) with an independent lossless re-read verification.
- **Vendor side-file embedding** (`vendor/` in the archive): preserve-by-default,
  gzipped, declared `proprietary`; YAML policy via `--config`, per-glob override
  via `--aux`, opt-out via `--no-vendor`.
- **`--via-msconvert`** — cross-vendor interim path through ProteoWizard
  `msconvert` (Agilent `.d`, SciEX `.wiff`, and anything msconvert reads).
- **`inspect`** (with `--json`) and **`tof-grid-probe`** / **`tof-grid`** (P5
  TOF-grid feasibility spike).
- **`--verify`** round-trip fidelity check (conformance validation is left to the
  independent `mzpeak-validate` tool).
- Stable exit codes: `0` ok, `1` generic, `3` unsupported.
- Optional, off-by-default build features for native vendor SDK readers:
  `bruker_sdk` (BAF), `agilent` (MHDAC), `sciex` (Clearcore2) — Windows-runtime,
  compile-verified.
- End-to-end corpus harness (`tests/run_corpus_e2e.sh`) and a full-data sweep
  runner (`tests/run_data_sweep.sh`).
- Documentation: README, [user manual](docs/USER_MANUAL.md), architecture
  ([PLAN.md](PLAN.md)), native-TOF design ([NATIVE-TOF-DESIGN.md](NATIVE-TOF-DESIGN.md)),
  CycloneDX SBOM, and third-party notices.

### Known limitations

- Native Agilent/SciEX/BAF readers are compile-verified but not yet
  runtime-tested (require a Windows host + licensed vendor DLLs).
- UV/PDA (non-MS) spectra in some mzML files are not carried into the archive.
- Thermo instrument error-log facet and the registered tof→m/z column transform
  are deferred pending upstream API support (see [HANDOFF.md](HANDOFF.md)).

[0.3.1]: https://github.com/okohlbacher/mzPeakConverter/releases/tag/v0.3.1
[0.3.0]: https://github.com/okohlbacher/mzPeakConverter/releases/tag/v0.3.0
[0.2.0]: https://github.com/okohlbacher/mzPeakConverter/releases/tag/v0.2.0
[0.1.0]: https://github.com/okohlbacher/mzPeakConverter/releases/tag/v0.1.0
