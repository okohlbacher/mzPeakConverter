# Vendored mzPeak reference crate: delta inventory and refresh to f8cdbd9 (2026-12-04)

`vendor/mzpeak_prototyping` was based on [HUPO-PSI/mzPeak `d094bc2`](https://github.com/HUPO-PSI/mzPeak/tree/d094bc2456a1035ee5ddb4b6c979e9e650b2509b). This note inventories the local delta against that base, records the refresh to [`f8cdbd9`](https://github.com/HUPO-PSI/mzPeak/tree/f8cdbd9) (main on 2026-12-04), and lists what was dropped, what moved into the converter, and what remains with an upstream PR draft for each kept bug fix and feature. Owner principle (BACKLOG, Vendoring exit): converge on upstream; every remaining deviation is measured, minimal, named, and a candidate for an upstream PR.

The per-hunk inventory is in [`vendor-delta-2026-12-04/`](vendor-delta-2026-12-04/) (`writer.tsv`, `reader.tsv`, `core.tsv`; one row per `diff -u` hunk of the pre-refresh copy against pristine `d094bc2`, line numbers in the pre-refresh file, columns: file, hunk start, added, removed, category, change id, output-affecting, note). Categories: (a) superseded by upstream `d094bc2`/`f8cdbd9`; (b) bug fix upstream lacks; (c) feature that could go upstream; (d) converter-specific; (e) churn or formatting.

## The four upstream commits (`d094bc2..f8cdbd9`)

| Commit | What it does | Effect here |
|---|---|---|
| `1faeaa8` checkpoint (J. Klein) | Tracks the spec's 2026-11-29 revision: `ScanSettings.targets` become `Target {id, parameters}` (id = position); `Contact` keeps `parameters` only (`name()` reads MS:1000586); `software_reference` → `software_id` and `scan_settings_reference` → `scan_settings_id` in `ProcessingMethod`/`InstrumentConfiguration`; spectrum spacing-model column `polynomial_delta_coordinate_interpolation` → `polynomial_delta_coordinate_interpolation_parameters`; selected-ion intensity column label `intensity` → `peak intensity`; builder field renames (`instrument_configuration_id`, `data_processing_id`). | Taken. Changes output by design (below). |
| `60b44a3` fix #47 (F. Rumenovski) | Reader: a null struct row of a grid column is `None` instead of panicking; the point reader returns `Ok(None)` for an index without rows. Writer: footers count the points actually written (`PointBuffers::add_arrays` counted nothing, chunked paths passed `chunks.len()`), null fill uses the post-strip length, `spectrum_data_point_count` no longer adds the peaks file. R: null-fill model. | Our copy already had all writer fixes (W-point-count, W-null-fill-n, W-facet-counts) and the null-struct-row fix; those hunks are now upstream's code. The point reader keeps ours (an empty array map, see R-empty-point-spectrum). |
| `9754902` merge | Merge of the above. | — |
| `f8cdbd9` fix undefined symbol | Python `provenance.py` only; regenerated example archives. | None on Rust. |

## Delta size

Measured with `diff -u` over `src/`, `examples/` and `Cargo.toml` (every `+`/`−` line, blank lines included):

| | Files | Added | Removed | Hunks |
|---|---|---|---|---|
| Before: pre-refresh copy vs `d094bc2` | 41 | 11,192 | 4,053 | 636 |
| After: refreshed copy vs `f8cdbd9` | 35 | 10,730 | 3,517 | 571 |

The 1,026 removed lines of `src/reader/visitor/*.rs` in both rows are upstream's `02f49d9` visitor split, which the copy does not take (R-visitor-split, below).

### By category (inventory rows; the visitor-split file deletions are not rows)

| Category | Before: hunks, +, − (change ids) | Dropped or absorbed | Left: hunks, +, − |
|---|---|---|---|
| (a) superseded | 28, +61, −414 (8) | all 28 | 0 |
| (b) bug fix | 216, +2,983, −1,265 (89) | 0 | 216, +2,983, −1,265 |
| (c) upstreamable feature | 198, +3,682, −778 (67) | 0 | 198, +3,682, −778 |
| (d) converter-specific | 125, +3,301, −325 (36) | 3 moved out (+304) | 122, +2,997, −325 |
| (e) churn | 66, +1,165, −245 (23) | 37 (+82, −109) | 29, +1,083, −136 |
| Total | 633, +11,192, −3,027 | 68 (+447, −523) | 565 |

The refresh adds back a few small hunks: serde aliases that keep pre-refresh archives readable (`software_reference`, `scan_settings_reference`, bare-list targets), the spacing column read under both names, and the renamed spacing constant.

### Per file

| File | Before +/− (hunks) | After +/− (hunks) |
|---|---|---|
| Cargo.toml | +19 / −13 (3) | +18 / −9 (4) |
| examples/compare_paths.rs | +265 / −0 (1) | — |
| examples/convert.rs | +46 / −199 (17) | — |
| examples/convert_thermo.rs | +4 / −4 (3) | +2 / −2 (2) |
| examples/grid_enc_error_bruker_tdf.rs | +0 / −78 (1) | — |
| examples/grid_enc_error_check.rs | +0 / −120 (1) | — |
| examples/peek_peaks.rs | +31 / −0 (1) | — |
| examples/read_spectrum.rs | +7 / −10 (2) | — |
| examples/verify_signatures.rs | +10 / −4 (1) | +10 / −4 (1) |
| src/archive/file_index.rs | +33 / −4 (10) | +24 / −3 (8) |
| src/archive/object_store_async.rs | +103 / −31 (5) | +103 / −31 (5) |
| src/archive/sync.rs | +201 / −79 (26) | +201 / −79 (26) |
| src/buffer_descriptors.rs | +157 / −20 (28) | +157 / −20 (28) |
| src/chunk_series.rs | +800 / −208 (44) | +800 / −208 (44) |
| src/cv_scope.rs | +295 / −0 (1) | +295 / −0 (1) |
| src/filter.rs | +11 / −23 (1) | +11 / −23 (1) |
| src/grid.rs | +144 / −45 (17) | +144 / −36 (15) |
| src/lib.rs | +1 / −0 (1) | +1 / −0 (1) |
| src/param.rs | +1044 / −111 (34) | +1034 / −105 (32) |
| src/peak_series.rs | +90 / −26 (3) | +90 / −26 (3) |
| src/reader.rs | +704 / −365 (51) | +696 / −353 (50) |
| src/reader/chunk.rs | +316 / −187 (31) | +307 / −179 (28) |
| src/reader/index.rs | +119 / −81 (9) | +118 / −81 (8) |
| src/reader/metadata.rs | +380 / −155 (40) | +378 / −149 (38) |
| src/reader/object_store_async.rs | +96 / −56 (7) | +96 / −56 (7) |
| src/reader/point.rs | +579 / −100 (18) | +571 / −97 (16) |
| src/reader/utils.rs | +39 / −0 (1) | +39 / −0 (1) |
| src/reader/visitor.rs | +1722 / −482 (40) | +1721 / −478 (37) |
| src/reader/visitor/curie_array_visitor.rs | +0 / −451 (1) | +0 / −451 (1) |
| src/reader/visitor/generic.rs | +0 / −410 (1) | +0 / −410 (1) |
| src/reader/visitor/hierarchical.rs | +0 / −165 (1) | +0 / −165 (1) |
| src/spectrum.rs | +29 / −7 (7) | +29 / −7 (7) |
| src/validation.rs | +13 / −7 (7) | +12 / −6 (6) |
| src/writer.rs | +737 / −131 (50) | +735 / −125 (47) |
| src/writer/array_buffer.rs | +551 / −57 (38) | +531 / −42 (33) |
| src/writer/base.rs | +463 / −210 (32) | +454 / −201 (26) |
| src/writer/builder.rs | +90 / −13 (8) | +79 / −2 (5) |
| src/writer/mini_peak.rs | +526 / −31 (6) | +526 / −31 (6) |
| src/writer/row_group.rs | +268 / −0 (1) | +268 / −0 (1) |
| src/writer/split.rs | +61 / −51 (13) | +42 / −19 (7) |
| src/writer/visitor.rs | +1238 / −119 (74) | +1238 / −119 (74) |

## What changed in this refresh

- **Merged `d094bc2..f8cdbd9`** by three-way merge per file (base `d094bc2`, ours, theirs `f8cdbd9`); 27 conflicts in 7 files. Upstream's text where it covers ours: `reader/chunk.rs` null struct rows, `writer/base.rs` `add_arrays(.., n_pts, ..)`, `array_buffer.rs` null fill and counting (one double count the clean merge produced in `PointBuffers::add` removed). Ours kept where it is a superset: per-facet footer counts (`writer.rs`), the empty-spectrum reader result (`reader/point.rs`), the Draft 6 spectrum builders. Upstream's renames applied to our builders; our serde attributes now sit on upstream's field names.
- **Dropped (e):** rustfmt-only hunks in `writer/split.rs` (6), field-order swaps in `writer/builder.rs` (2), a blank line and an unused-import removal in `writer/base.rs`, reader reformatting in `reader.rs`, `reader/metadata.rs` (2), `reader/visitor.rs` (3), `reader/chunk.rs` (2), `reader/point.rs` (2, `iter()`+filter vs `iter_non_index_arrays()`), an unused `peak_point_index` field in `reader/index.rs`, a local in `param.rs`, the `has_grid_for` removal in `grid.rs` (2), a message typo in `validation.rs`, the end-of-file newline in `archive/file_index.rs`, and Cargo.toml blank lines. The builder API now uses upstream's names again: `add_mapping`, `extend_mappings`, `array_mappings`, `add_spectrum_array_mapping`, `add_spectrum_peak_array_mapping`, `add_chromatogram_array_mapping` (converter call sites in `src/main.rs` and `src/intensity_precision.rs` follow). Two upstream compiler warnings return with upstream's code (`array::Array` unused in `writer/base.rs`, `has_grid_for` unused).
- **Dropped (a):** the stale `examples/convert.rs` and `examples/read_spectrum.rs` are upstream's files again, `examples/grid_enc_error_check.rs` and `examples/grid_enc_error_bruker_tdf.rs` are restored, `examples/convert_thermo.rs` keeps only its f64 series-time build fix.
- **Moved out (d):** `examples/compare_paths.rs` (native vs msconvert peak comparison, public API only) is now the converter's `examples/compare_paths.rs`; `examples/peek_peaks.rs` (an ad-hoc `tof_c0/c1` probe) is deleted; `FileIndex::acquisition_wall_clock` is the converter's `acquisition_wall_clock` in `src/main.rs`.

### Output changes by design (upstream `1faeaa8`)

Measured on 18 inputs against a `main` (`ec51b57`, v0.19.4) build; parsed index and every member compared (zip bytes and index key order differ between two runs of the same binary, because the index metadata map is a hash map):

1. `spectra_metadata.parquet`: column `polynomial_delta_coordinate_interpolation` is now `polynomial_delta_coordinate_interpolation_parameters` (index `column_mapping` name `polynomial delta coordinate interpolation parameters`, same MS:1003821); values identical. Every input (the column exists on every run).
2. Selected-ion tables (`spectra_metadata_selected_ions`, chromatogram selected ions): the `column_mapping` label of the MS:1000042 column is `peak intensity` instead of `intensity`. Every input.
3. `scan_settings_list[].targets[]` gain `"id": "<position>"`, in the index and in the Parquet footer copies. Only inputs with a `<targetList>`: the tiny pwiz fixtures (`tiny.pwiz.1.1.mzML`, `tiny_centroid_only.mzML`, `two_precursors.mzML`).
4. An instrument configuration's scan-settings link is written as `scan_settings_id` (the spec's key) instead of `scan_settings_reference`; still omitted when absent. None of the 18 inputs has one; `tests/draft6_scan_settings_reference.rs` covers an mzML with `scanSettingsRef`.
5. A rewrite of an archive written before the refresh gives its scan-settings targets their position as `id` (`normalize_wire_metadata`), so rewritten and freshly converted archives agree.

No signal, metadata value or row group changed anywhere else. The reader accepts both spacing-column names and both instrument keys, so archives written before the refresh read and export identically (checked: mzML export of `main` archives with the new build equals `main`'s own export, order-insensitive).

Not taken from `1faeaa8`, because the converter writes contacts itself (`src/mzml_contact.rs`): Draft 6's dedicated `contact_name`/`contact_affiliation` fields stay in the archive. The spec revision of 2026-11-29 dropped them (`file_description.md`: parameters only); that is a converter decision, listed under open points.

## What remains, and what could go upstream

The remaining (b) and (c) changes are grouped into upstream pull requests below; change ids refer to the TSVs. "Output" means archives change when upstream takes it, which matters for byte-comparability on the switch (BACKLOG item 6).

### Bug fixes (b)

1. **Writer: per-facet footer counts and point counts** (W-facet-counts; the `mini_peak.rs` chunked path still passes `chunks.len()` upstream). After #47 the spectra-data footer counts points correctly, but `spectrum_count` on a data facet still states the run total and the peak facet's chunked path still counts chunk rows. This PR makes `spectrum_count` on a data facet one past the largest entry index with a row in that file and the point count the points in that file, including the chunked peak facet, so a centroid-only run declares 0/0 on its empty `spectra_data` and a reader that bounds by the count still reaches the last profile spectrum of a mixed run. Output: footer metadata.
2. **Writer: errors instead of panics on open and finish** (W-try-new, W-peak-writer-fail, W-drop-panicking, A-zip-finish). Adds `try_new`/`try_build`, propagates I/O errors out of the open and finish paths, fails when the peak writer cannot be created instead of continuing with a default writer that produces a wrong archive, does not finish an archive from `Drop` while a panic unwinds, and makes `ZipArchiveWriter::finish` write the central directory and report errors rather than relying on `Drop`. No output change.
3. **Writer: schema sampling that sees the arrays the run has** (W-wavelength-sample, W-peak-sample-profile, W-data-sample-centroid, W-sample-fallback, W-centroid-extra-arrays, W-prune-null-twin). Keeps wavelength spectra out of the MS array sample, skips profile spectra without a peak set when sampling the peak facet and centroid spectra when sampling the data facet (W-data-sample-centroid, 2026-12-04: `write_spectrum_data` routes every centroid spectrum to the peak facet), scans forward when every control-point spectrum is empty (routine for ion-mobility ramps), writes per-peak arrays beyond the centroid peak set instead of dropping them, and removes all-null duplicate columns of one array from `spectra_peaks`. Output: schemas of affected runs.
4. **Writer: one column per logical array** (A-one-column-per-array, A-route-variant, A-merge-field-meta, A-index-dtype, C-field-alias, C-uneven-arrays, PS-schema-match, PS-saturating-cast). An array whose dtype or unit label varies between spectra is routed to its canonical column with a lossless cast instead of panicking with "Unexpected field" or spilling to auxiliary arrays; narrowing saturates instead of wrapping; arrays of a different length go to auxiliary arrays instead of panicking; the array index declares UInt64 for the series index. Output: affected runs only.
5. **Writer: absent values written as null** (V-absent-null, B-stated-time, V-chrom-type, V-sel-ion-index, V-curie-display, V-param-list-json). Injection time, collision energy, selected-ion m/z and intensity, NaN mobility, target-only isolation offsets and infinite observed m/z are null rather than 0, NaN or ±inf; an unstated scan time is null; SIM/SRM chromatograms get MS:1001472/1001473 instead of two Agilent instrument terms; `selected_ion_index` is unique per ion; CURIEs of an unknown CV and list or buffer parameter values no longer panic. Output: metadata values.
6. **Writer: null-marking and zero-run scope** (A-null-zero-scope, B-zero-mask-flag, C-null-marking-semantics, C-zero-run-typed, F-all-zero-profile, B-unknown-profile, A-empty-chunk-schema). Applies zero-intensity null marking only where a reader can reconstruct the coordinates (delta m/z or grid), honours `mask_zero_intensity_runs` on the chunked path, keeps the end points of an all-zero profile, works on the declared intensity type, treats Unknown continuity like profile, and gives an empty chunked facet a chunk schema. Output: affected spectra.
7. **Chunk encoding: exact bounds and safe fallbacks** (C-chunk-bounds-encode, C-chunk-bounds-exact, C-zero-coordinate-chunk, C-numpress-zero-nulls, C-secondary-grid-rows, C-chunk-encode-fallbacks). A single-point chunk no longer gets `chunk_end = 0.0` (also present in upstream's own `diaPASEF.grid.mzpeak`); chunk bounds equal the decoded end points for delta, Numpress and grid; a chunk at coordinate 0 survives; real zeros in Numpress payloads are not turned into nulls; a secondary grid column decodes every row; single-value or gap-reversing Numpress chunks and grids without a model fall back to basic encoding. Output: chunk bounds of affected chunks.
8. **Grid fitting** (G-fit-error-magnitude, G-degenerate-fit, G-empty-array). Compares the fit error's magnitude against the tolerance (the signed maximum accepted fits with large negative error), and guards degenerate fits and empty arrays. Output: grid choice on affected spectra.
9. **Buffer descriptors and index entries** (B-uint64-index, B-field-name-leaf, B-index-entry-lookup, B-grid-column-name, B-index-name). UInt64 index columns no longer hit `todo!`, `field_name()` returns the leaf, lookup prefers the signal column over an index column of the same type, and a grid struct column is always `<array>_grid`.
10. **Metadata: CV version and parameter values** (P-ms-cv-version, P-value-json-panics, P-run-params, S-observed-im-accessions). The MS `cv_list` entry states the embedded vocabulary's release with a resolvable URI instead of the hard-coded 4.1.249; NaN, infinite, buffer and nested list parameter values serialise instead of panicking; run parameters survive the mzdata round trip; lowest/highest observed ion mobility use MS:1003437/1003438. Output: `cv_list`, ion mobility summary columns.
11. **Reader: optional facets and error propagation** (R-optional-facets, R-propagate-errors, R-by-id-delegate, R-sparse-index, R-null-zip, R-null-polarity, R-scalar-mobility, R-promoted-params, R-empty-point-spectrum). A missing chromatogram, scans, precursors, selected-ion or wavelength facet reads as absent instead of failing; Parquet decode errors propagate instead of disappearing in `flatten()`; `get_spectrum_by_id` goes through the index path; sparse indices left by a filtered rewrite, nulls in zipped columns, a null polarity, unfamiliar mobility terms and unknown-accession columns no longer panic or misalign; a spectrum without points reads as an empty spectrum (upstream #47 returns `None`, which the by-index path then reports as missing signal).
12. **Reader: precursors and selected ions** (R-precursor-join, R-precursor-order, R-chrom-precursor-mapping, R-activation-columns, R-facet-load-all-readers). Joins selected ions to their precursor by (source, parent) key instead of a sorted scan, keeps precursor row order, uses the chromatogram facet's own column mappings, reads promoted `dissociation_method`/`collision_energy` columns, and loads the facets through `metadata_reader()`. Upstream reverses precursors on purpose; that needs a decision with Joshua.
13. **Reader: chunk decoding** (R-aux-arrays, R-chunked-peaks, R-chunk-null-bounds, R-chunk-single-point, R-chunk-signal-arrays, R-chunk-bounds-by-name, R-grid-decode-validate, R-grid-secondary-name). Returns auxiliary arrays for chunked spectra and peaks, dispatches a chunked peak facet before the point cache (it read as empty), keeps single-point chunks with their axis type and entity, does not emit bound or encoding columns as arrays, takes bounds by name, validates grid rows against chunk bounds instead of panicking, and names a decoded secondary grid column after its array.
14. **Reader: page indices and range queries** (R-page-index-missing, R-range-overlap-mask, R-axis-by-role, R-chunk-mz-bounds-index, R-wavelength-index, R-wavelength-scans, R-null-marked-query, R-point-query-schema). A file without a page index falls back to row-group statistics instead of reading empty spectra with exit 0; start/end page masks intersect correctly; axis indices are found by role; the chunk m/z bounds and wavelength indices use the right columns; wavelength scans are indexed; null-interpolated runs split across batches decode; point queries use the projected schema.
15. **Provenance verification** (V-hash-partial-write, V-truncated-segment, V-unsigned-no-panic, EX-verify-errors). Hashes partial writes correctly, rejects truncated segments, and returns errors for unsigned segments and in the `verify_signatures` example.
16. **Archive members** (A-chrom-products-map, A-provenance-map, A-dir-member-guard, EX-thermo-build). Maps chromatogram products and the provenance signature in the entity table, lists directory-archive members from the index only with a path-traversal and symlink guard, and fixes the `convert_thermo` example build (f64 series time).

### Features (c)

17. **Byte-capped, entry-aligned row groups and memory-bounded flushing** (W-rowgroup-cap with `writer/row_group.rs`, W-flush-mem, W-parallel-encode). Adds `row_group_bytes` beside the row cap, cuts row groups at entry boundaries, flushes on a memory or point ceiling, and encodes the peak facet in parallel, byte-identical to serial. Output: row-group layout (BACKLOG item 4).
18. **Encoding policy hooks** (B-encodings, B-col-encodings). Byte-stream-split without dictionary for intensity, bounds, grid and `_index` columns, overridable per column role through `DataColumnEncodings` in `WriteBatchConfig`; the `WriterProperties` hook proposed to Joshua. Output: Parquet encodings (BACKLOG item 6).
19. **Draft 6 products facets** (W-products, A-spectrum-products, R-spectrum-products, R-chrom-products). Writes and reads the spectrum and chromatogram products facets of Draft 6.
20. **Draft 6 metadata completeness** (V-precursor-ms-level, V-precursor-chain, V-activation-root, V-im-frame, V-time-metacol, V-wl-range, V-wavelength-scan, V-imaging-position, V-col-param-dedup, V-aux-schema, S-aux-array-wire, S-aux-dp-carry, V-native-id-format, W-native-id-format, R-precursor-ms-level, R-precursor-native-id, R-scan-time-units, R-unmapped-terms, R-draft6-column-names). Precursor `ms_level`, replicated MSn selected-ion chains, MS:1000044 for an unstated activation, the frame representation, time units, the stated wavelength range, imaging `position_x/y/z`, no repetition of column-stored terms in `parameters`, a non-nullable auxiliary-array struct with Int64 `items`, the nativeID format inferred from ids; the reader side of each.
21. **Processing references** (W-proc-default, V-entity-proc-ref, W-chrom-array-proc, B-array-processing-refs, R-processing-refs, P-processing-id-strings). Per-entity and per-array `data_processing_id`, written as null when it equals the run default, read back into mzdata's own fields.
22. **CV list completeness and CV terms** (CV-scope with `cv_scope.rs`, W-cv-scope, P-mandatory-cv-terms, P-software-name-rule, V-param-terms, G-bruker-grid-accessions, B-default-units, B-buffer-priority-omit, C-sorting-rank-none, C-bounds-axis-dtype, C-chunk-values-nonnull, A-chrom-intensity-unit, P-unit-accession-padding). `cv_list` declares every CURIE prefix the archive uses or the write is refused; a mandatory file-content term and the custom-software naming rule; current names for obsolete terms; the assigned Bruker grid accessions MS:1004030/1004031 instead of placeholders; required units; chunk bounds in the main-axis type; no sorting rank on derived columns.
23. **Archive reading** (A-index-required, A-roles-from-manifest, A-unpacked-dir-source, A-has-entry, P-mzpeaknet-compat, B-array-index-lenient, R-meta-prefetch, R-peak-arrays, R-try-get-spectrum, R-ascii-arrays, R-chunk-column-roles, R-list-widen, R-pub-accessors, P-scan-settings-wire, W-sample-iter, CARGO-msrv, DEP-arrow60, V-reexport). The index is required and member roles come from it, unpacked directories open as archives, mzPeak.NET's null `term_marker` reads, metadata is prefetched in batches, a peak-arrays API and `try_get_spectrum`, ASCII arrays (MS:1001479), chunk roles from the array index, `list` and `large_list`, legacy bare-list scan-settings targets, schema sampling from an iterator; Arrow/Parquet 60.

24. **Page size, page version and encoding policy** (W-size-policy, added 2026-12-04 on `feat/dec-int`; owner decision of that day, measurements in the size study). `DATA_PAGE_WRITER_VERSION` = `PARQUET_1_0` for every table (`spectrum_metadata_writer_props`, `generic_data_writer_props`, `spectrum_data_writer_props`; upstream writes 2.0, whose pages keep repetition and definition levels uncompressed); chunk facets take the whole page size (1 MiB) instead of a quarter, a column that keeps its dictionary after every rule and override stays at a quarter (`set_column_data_page_size_limit`); metadata tables: `*index` integer columns delta-packed with the dictionary off (the requested DELTA was overridden by the global dictionary, the same precedence the `_index` data rule works around) and float columns byte-stream split with the dictionary off; `<axis>_grid.parameters` byte-stream split with the dictionary off and outside the `DataColumnEncodings` role overrides; `METADATA_ZSTD_LEVEL` = 9 (upstream 3). Both constants are exported from `writer` so the converter's filter lane and side tables use them. About 95 lines in `writer/base.rs` and one export in `writer.rs`. Upstream PR: a `WriteBatchConfig` knob for the page version and a per-column page size for dictionary columns, plus the metadata dictionary fix. Output: Parquet layout only, every decoded value identical (16 corpus archives −4.1 % with the converter's zstd 9 and intensity trial).

25. **No chromatogram facets for a run without chromatograms** (W-chrom-absent, 2026-12-04, owner decision): `finish_parquet_inner` writes no `chromatograms_*` member when no chromatogram was written and puts the run metadata into the index directly (the last member used to carry that step). Replaces audit #4's present-and-empty facets. Upstream writes the facets always; the spec makes them optional. Output: those members and index entries absent.

### Converter-specific (d), staying in the vendored crate

No clean seam today; each needs a hook upstream or retires with an old layout:

- **Legacy layouts and readers:** R-point-grid (0.9–0.13 point-grid decode, ~590 lines), R-legacy-grid-producer, C-main-grid-verify, B-point-grid-transforms, G-sqrt-scale-form, C-ims-chunked/W-ims-chunked (`--ims-chunked`), R-legacy-run-read. Retire after the corpus rebuild (BACKLOG item 1 and 2 notes).
- **MZP vocabulary:** P-mzp-cv (BACKLOG item 3).
- **Converter metadata policy:** P-param-wire-policies, P-wire-normalize (`normalize_wire_metadata`, called from `writer/base.rs`; needs a metadata hook), P-instrument-scan-settings-ref, P-renumber-moved (component order is not renumbered on read; upstream renumbers 1..n), P-contacts-converter-owned, V-iso-window-params, V-precursor-ordinal, R-precursor-owner-hint, R-precursor-mobility-window, V-dangling-ic, V-mzless-summary, W-obsolete-preview, W-signal-tally, W-secondary-nocount, S-unstated-time, R-zero-intensity.
- **Writer knobs:** W-rowgroup-rows-env (`$MZPC_ROW_GROUP_ROWS` read inside the crate; moving it means setting `row_group_size` at every converter writer construction, including the rewrite paths, which is not small), W-layout-family (a warning; removing it touches the `make_peaks_writer` signature at three call sites), B-grid-axis, B-peaks-apart, W-custom-peak-axis, A-finish-preserving-index.
- **Reader policy:** R-no-synth-chrom (no synthesized TIC/BPC through the `ChromatogramSource` trait; the converter could call the inherent methods instead, but trait-based consumers such as mzdata's mzML writer would then synthesize chromatograms on export).
- **Not taken from upstream on purpose:** V-term-marker (upstream `02f49d9` marks derived CURIE columns `term_marker=true`; taking it changes output) and R-visitor-split (upstream's split of `reader/visitor.rs` into `visitor/*.rs`, which also carries a precursor refactor that changes output). About 790 of the split's ~1,025 added lines are moves; the rest are our reader changes listed above.
- **Dependencies:** DEP-workspace-pins (Arrow/Parquet 60.2, exact mzdata pin, rayon, mzdata path patch).

## Verification

- Inputs (18): `tests/fixtures` tiny.pwiz, tiny_centroid_only, two_precursors, pda_uv; `tests/data` mixed_precision, mz_lattice_1e4, small.RAW; Thermo PXD018751 SZB8110142.RAW; timsTOF PXD059079 `…_2485.d`; imzML Example_Processed and Example_Continuous; Shimadzu Blind_P1_pos_012.mzML; SCIEX SWATH via mzML (`swath.api-sample-centroid.mzML.gz`); upstream fixtures small.mzML, the DAD mzML, the n40C subset, imaging Example_Processed, diaPASEF.d. Default options, `main` (`ec51b57`) build against the refreshed build: every difference is one of the five listed above; the shrink after the merge changed no member of any archive.
- `mzpeak-validate` 0.10.0 and the unreleased validator (catalog 1.24): every archive PASS with 0 errors on both builds; warning sets identical between `main` and the refreshed build.
- Converter suite `cargo test --release`: 783 passed, 0 failed, 22 ignored (75 test binaries). Standalone reference tests at `f8cdbd9` fixtures: `cargo test --lib` 142 passed; `cargo check --examples` builds, including the restored upstream examples.

## vendor/mzdata

`vendor/mzdata` is a `[patch.crates-io]` copy of mzdata 0.68.0, unchanged in this refresh. Its delta against the crates.io release: 7 files, 31 hunks, about +146/−110 lines. `Cargo.toml` pins `thermorawfilereader` 0.8.2; `io/imzml/reader.rs` accepts imzML without UUID or `.ibd` checksum; `io/mzml/reader.rs` reads product isolation windows and keeps a binary array's processing reference as stated (no inheritance from the spectrum); `io/mzml/reading_shared.rs` (unit accessions); `io/mzml/writer.rs` writes entity and array processing references, literal processing parameters, and scan `sourceFileRef`/`externalSpectrumID` (the recent writer patch), with the constants re-exported from `io/mzml/mod.rs`; `io/thermo/reader.rs` trims trailer values and skips empty ones. Each is an upstream mzdata candidate.

## Open points

- ~~Spec keys the current copy still writes differently from the 2026-11-29 spec: scan settings `source_file_references` (spec `source_file_ids`; upstream writes `source_file_refs`), auxiliary arrays `data_processing_ref` (spec and upstream `data_processing_id`), and the contacts' dedicated `contact_name`/`contact_affiliation` fields (dropped by the spec revision). Each changes output; not part of this refresh.~~ Done on `feat/dec-int` (2026-12-04): `ScanSettings` writes `source_file_ids` (reads it, `source_file_references` and `source_file_refs`; `normalize_wire_metadata` migrates the old keys); `AuxiliaryArray.data_processing_id` as upstream (serde alias for the old name; the Parquet column was already `data_processing_id`); contacts are parameters only, converter side (`src/mzml_contact.rs`, no vendored change). Upstream still writes `source_file_refs`: a one-line PR candidate.
- Upstream renumbers instrument components 1..n on conversion from mzdata; the copy keeps the source's order values.
- The index metadata and some shared parameter groups follow hash-map order, so two conversions of one input differ in zip bytes; contents are identical. A sorted map would make archives byte-reproducible.
