# Draft 6 conformance plan

Baseline: mzPeakConverter 0.18.0 (c4db6fc). Target: [HUPO-PSI mzPeak 0.9 Draft 6 at cf1db41](https://github.com/HUPO-PSI/mzPeak-specification/tree/cf1db4162920b1109f8707ad3b804d870779e280) (since 0.19.0; the release candidates were checked against `d62f97c`, which predates the `software_id` key). Treat the current JSON schemas, physical Parquet requirements and semantic requirements as independent checks. The 0.9.25 validator uses an earlier profile.

| Work | Acceptance evidence |
|---|---|
| Archive integrity | Propagate late ZIP failures, protect an existing destination and verify stored members and full SHA-512 digests. |
| Signal encoding | Compare indexed queries with full decoding at a fitted endpoint. Check Numpress, grid and plain chunk bounds, transform placeholders, entity index and axis ranks for every entity and layout. |
| Parallel and auxiliary arrays | Exercise shorter and longer arrays in point and chunk layouts, verify all bytes, decoded element count and order. |
| Grid vocabulary | Resolve model and coefficient order against the declared PSI-MS release, cover historical archives and test native TDF where available. |
| JSON metadata and vocabulary | Validate the complete run and index against the pinned schemas. Check zero-based source orders, acquisition software references, extra CV prefixes and processing references at entity and array scope. |
| MSn and chromatograms | Verify a multilevel precursor chain, product isolation, chromatogram reference namespace, distinct synthesized IDs and intensity-unit declarations. |
| Rewrites and imaging | Rename actual members and axes, filter with and without signals, compare metadata counts and selected values. Check optional and unknown members, imaging position pairs and grid cardinality before and after filtering. |
| Parquet physical properties | Inspect column and offset indexes and statistics on all written row groups, including all-null repeated leaves. |
| Release | Run local regression tests and independent Draft 6 checks. Stage a representative multi-accession PXD corpus on IBMI and compare source and outputs, including rewrites and round trips. Record versions, accessions, command modes, failures and untested paths. Repeat independent adversarial review on the integrated candidate and rerun affected tests. |

The dependency refresh uses the last fully tested candidate (`5f196cc`, 0.19.0-rc.7) as the numerical baseline. It adds three acceptance checks before the new candidate can be tagged.

| Work | Acceptance evidence |
|---|---|
| Refresh upstream Rust dependencies | Compare the local library fork with the current HUPO-PSI reference source and the October experimental re-vendor. Pin the revisions, test the patched reader and writer against the complete PXD and published corpora, and record deliberate version holds with the dependency that requires them. |
| Reconcile historical examples and decisions | Identify unique tests, benchmarks, calibration observations and review notes in the separate converter checkout. Exercise the supplied examples and preserve their provenance, historical failures, corrections and scope. |
| Verify independent implementations | Record the actual upstream revisions and releases for the validator, C++, Java, Python and .NET readers. Compare candidate outputs with the independent readers and with physical archive or instrument measurements where readers disagree. |

Track unresolved draft conflicts explicitly. In particular the contact rules disagree on dedicated fields and duplicate parameters. Treat optional provenance and SDRF conventions separately from Core requirements. A full-compliance claim requires demonstrated closure of the applicable mandatory requirements.

## Contact metadata

The file description schema requires writers to use `contact_name` and
`contact_affiliation` instead of MS:1000586 and MS:1000590 parameters. The
Draft 6 `contact_must` rule requires both accessions in
`contacts[].parameters[]`. Both requirements cannot be met for the same
contact. With `--keep-contact`, the converter writes stated names and
affiliations in the dedicated fields, carries the remaining parameters,
and uses the dedicated fields to restore mzML contact CV terms on export.
A validator applying `contact_must` to these archives may reject the contact.

An upstream resolution would check the dedicated fields directly when a contact is present and specify whether a contact can omit affiliation. That would let one test case express the permitted representation and field cardinality. Until then the checker rejects the duplicate representation and reports the literal semantic-rule outcome separately. Migration retains advisory labels by accession. Conflicting name or affiliation values produce an error before an existing destination is replaced.

## What would close the outstanding findings

| Open question | Evidence needed to close it |
|---|---|
| Two mandatory representations for a retained contact | Align the semantic mapping with the file-description schema. Revalidate the retained-contact fixture and the deliberate duplicate-field control against the same published revision. |
| Meaning of a leading pair of null coordinates | Publish the expected decoded values and boundary behavior for the disputed sequence. Compare both full decoding and indexed range queries against that vector. [Upstream issue 12](https://github.com/HUPO-PSI/mzPeak-specification/issues/12) |
| Applying mzML vocabulary rules to Parquet tables | Specify the physical locations that satisfy scan combinations and compression rules in point and chunk layouts, and correct the sample-source rule's accession or label. Run the table auditor on those examples. |
| Independent full-corpus exchange | Repeat the full comparisons with implementations that read the unitless entity ordinal, standard scan-setting targets and the Bruker grid. Include trace labels, units, values, auxiliary arrays and linked metadata at the scope specified by the draft. Preserve the original files and independent results where implementations disagree. [Conformance demonstration](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/docs/conformance.md) |

## Processing references

The archive index carries the run defaults and full processing pipelines. A
chromatogram array column with a single applicable pipeline across its traces
names it in the Parquet array index. The entity row records its own processing
reference. When an array's pipeline varies across rows and disagrees with the
entity pipeline, the converter stores the exact per-array references in the
entity's `mzML array processing overrides` parameter. On mzML export, a distinct entity pipeline is written as the standard `dataProcessingRef` attribute. An array that selects a different pipeline from that entity also receives a standard attribute, including when that array uses the run-default pipeline. This extension requires a
reader that understands it. The standard Draft 6 fallback applies to other
readers.

A literal mzML user parameter can have the same name as a converter processing marker, even when its value is a declared pipeline ID. The converter escapes these literal names on import and restores them on mzML export. For older converter-generated mzML, recovery checks the recorded writer version, generated default pipeline and conversion method before interpreting the historical markers. A user-authored parameter identical to a historical marker inside that same historical output is intrinsically ambiguous. Current output carries explicit processing in the standard mzML attributes.

The [field encoding test](../tests/processing_field_types_e2e.py) constructs two independent Parquet fixtures with PyArrow. Run it with `--binary`, `--fixture tests/fixtures/tiny.pwiz.1.1.mzML` and an empty `--artifacts` directory. The [historical marker test](../tests/processing_markers_e2e.py) uses an RC10 binary alongside the candidate and chains each input and executable to the build manifests recorded in the release evidence. Both tests check the standard attributes in the exported mzML.

A filtered archive's index carries the new processing pipelines. Some source
facets also contain optional snapshots of run-level metadata in their footers.
Those snapshots are carried through a rewrite as source metadata. The archive
index holds the current run-level metadata.


## Reproducing the checks

The Rust tests exercise the converter through its normal CLI. The Python gate
loads the JSON schemas from a local checkout and verifies actual ZIP and Parquet
contents using PyArrow. The gate documents which semantic checks it implements.

```sh
git clone https://github.com/HUPO-PSI/mzPeak-specification.git /tmp/mzpeak-draft6
git -C /tmp/mzpeak-draft6 checkout cf1db4162920b1109f8707ad3b804d870779e280
cargo test --release --locked
python -m pip install pyarrow==26.0.1 numpy jsonschema referencing pynumpress==0.1.5 lxml==6.2.0
MZPEAK_SPEC=/tmp/mzpeak-draft6 MZPEAK_CONVERT=./target/release/mzpeak-convert \
  python -m unittest discover -s tests -p 'test_*draft6*.py'
target/release/mzpeak-convert tests/fixtures/tiny.pwiz.1.1.mzML -o tiny.mzpeak --force
python tools/check_draft6.py --deep-signal --spec /tmp/mzpeak-draft6 --json tiny-check.json tiny.mzpeak
python tests/zip_finalization.py target/release/mzpeak-convert
```

## Signal ontology checks

Supply local OBO snapshots to check the ancestry and status of each signal array
index's `data_type`, `array_type`, and `unit` terms. The gate reports separate
errors for an unavailable vocabulary, an unknown term, an obsolete term, or
incorrect ancestry. For a declared imaging profile, the checker reads the scan position columns and their mappings, checks XY null pairing and the presence of at least one positioned scan, and verifies the grid count, unit declarations and IMS commit URI. A supplied Units of Measurement ontology also verifies the ancestry of physical length units. Pixel coordinates can use absolute stage indices. Omitting `--obo` runs the archive checks alone. [Imaging validation requirements](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/docs/profiles/imaging.md#what-a-validator-checks)

| Snapshot | SHA-256 |
| --- | --- |
| [PSI-MS 4.2.18](https://raw.githubusercontent.com/HUPO-PSI/psi-ms-CV/v4.2.18/psi-ms.obo) | `dc44e4de316d35f1ad62d018b921647c08ba9c36b5aae8cb970d733cd174a221` |
| [Units of Measurement 2026-01-16](https://purl.obolibrary.org/obo/uo/releases/2026-01-16/uo.obo) | `a9d9fe43416f1fc8e07dc9c1cf968443f317cc0bc2f0a9c28f53505853898815` |
| [Units of Measurement 2026-10-12](https://purl.obolibrary.org/obo/uo/releases/2026-10-12/uo.obo), additional RC12 compatibility check | `ade7be5a515551d3d653bda8ad256563df322e83c96b41da4f848e8a470c2846` |
| [Imaging MS 1.1.0 at `2c28b05`](https://raw.githubusercontent.com/imzML/imzML/2c28b05ca297430303627d8c7d192cac1a2b1374/imagingMS.obo) | `17ffe976d212ee434e31e77a4b21b5b40788105bcacab336115c0a2ace42827d` |
| [Converter MZP 0.2.0](https://raw.githubusercontent.com/okohlbacher/mzPeakConverter/mzp-cv-0.2.0/cv/mzpeak.obo) | `8becada8856f82ed35e0d8c439c5032eea9e5d635c021fb16dc9b4a1a81a96c5` |

```sh
python tools/check_draft6.py --spec /tmp/mzpeak-draft6 \
  --obo psi-ms-4.2.18.obo --obo uo-2026-01-16.obo --obo cv/mzpeak.obo tiny.mzpeak
```

## Independent reader and validator compatibility

The mzPeakValidator 0.9.25 bundled profile predates Draft 6. On the tiny point/chunk
fixture it rejected `buffer_format: index` and the entity-key accession `MS:1003870`.
Both are required by the pinned draft. Retain the legacy validator result when
comparing reports across software versions.

The PXD mirror's OpenMS FileConverter (revision `70cebcd144`) reads the previous
converter's tiny archive. It rejects the Draft 6 example's unitless entity-index
entry. In a controlled test the same member payloads were readable after changing
that entry to a count unit. The generated archives follow the example's explicit
JSON null for the unit of an ordinal. [Signal array index example](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/docs/layouts/signal-data.md#array-index)

## PXD and public corpus runs

The IBMI manifest records the exact file in each mirrored accession, byte size,
storage mode, round-trip selection and expected diagnostic for the damaged RAW.
The runner records SHA-256 of each source and executable, CLI commands, entity
counts and three separate gate reports per readable case. Native acquisitions
also have comparisons against independently decoded instrument data.

```sh
python tests/pxd_e2e.py --stage --work "$SCRATCH_DIR" \
  --manifest tests/corpora/ibmi-draft6.tsv --binary "$BINARY" \
  --gate tools/check_draft6.py --spec "$SPEC" --obo "$PSI_MS_OBO" --obo "$UO_OBO" --obo cv/mzpeak.obo \
  --obo "$IMS_OBO" --deep-signal --jobs 5
python tests/public_reader_e2e.py --work "$PUBLIC_RESULTS" --corpus "$PUBLIC_ARCHIVES" \
  --tools /ceph/ibmi/abi/opt/pxd-mirror/site/tools.json --binary "$BINARY" --jobs 4
```

The public reader test reads the archives in `tests/corpora/public-draft6-urls.txt`
with OpenMS and the converter. It compares decoded arrays per native ID and
records missing entities, lengths, and differences in m/z, intensity, time and
wavelength. It reports explicit empty arrays separately from omitted empty
arrays. Intensity comparison uses the precision exposed by OpenMS.

## Extension vocabulary parameters

The converter preserves unmodeled vocabulary accessions in mzPeak JSON and
Parquet parameter fields. For mzML sources declaring a vocabulary mzdata
cannot represent, it preserves the literal accession on import without
assigning a PSI-MS or MZP meaning. mzML export uses a reversible user
parameter to carry the original parameter name, accession, and unit because
the mzdata mzML type supports a fixed set of vocabularies. Reimporting that
user parameter restores its literal fields. This applies to ordinary
parameters. Interpreting a signal encoding that depends on an unknown term
still requires a reader that implements the encoding.


## Software names in legacy rewrites

The rewrite uses controlled accessions to recognize software names. Fields
unrelated to software and literal labels are retained. If a legacy record has
no recognized software term, an unambiguous name supplied by the source can
be recorded as `MS:1000799`. An absent or ambiguous name, or multiple known
software names, causes the rewrite to fail. If a declared newer PSI-MS
release contains a term the converter cannot classify, the rewrite preserves
it and reports that its ancestry could not be verified.


## Full chunk and file-metadata checks

Use `--deep-signal` to decode each chunk in bounded batches. The report counts checks of parallel array lengths, ascending coordinates, encoded endpoints and per-entity totals. It handles basic, delta, linear Numpress, and supported grid encodings, including the calibrated Bruker m/z and inverse-mobility models. An unknown model, unavailable decoder or explicit sampling limit yields an incomplete result. A point-layout member has no chunks to decode. The regular gate still checks point counts, ordering, primitive types, foreign keys, page indexes and checksums.

With a PSI-MS OBO snapshot, the gate evaluates the mandatory file-level rules in the pinned `semantic_rules.json` for each applicable JSON record. Accessions determine software and hardware classifications. A compound instrument with unrelated controlled parameters still needs an instrument model, and each applicable source, analyzer and detector needs its own category. The contact conflict produces a separately identified warning. The release evidence also includes a separate table CV mapping audit against seven ontology snapshots. [Official file rules](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/schema/semantic_rules.json) · [Signal and indexing rules](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/docs/layouts/signal-data.md)


Run-level mzML parameters are stored in `metadata.run.parameters`, including
parameters from a referenced parameter group. Identical entries are emitted
once. mzML export restores scalar parameters in the run header. Arrays,
undeclared vocabulary bindings, and units without a known name travel in a
reversible user parameter that restores the original fields when reimported.


## Checking published archives after migration

The rewrite harness reads each input through the CLI, then checks the new index, Parquet layout, checksums, native IDs and MS levels. The report lists historical empty chromatogram placeholder rows separately. Supplying `--deep-signal` also decodes the chunk payloads.

```sh
python tests/public_rewrite_e2e.py --corpus "$PUBLIC_ARCHIVES" --output "$REWRITES" \
  --receipts "$REWRITE_REPORTS" --binary "$BINARY" --gate tools/check_draft6.py \
  --spec "$SPEC" --obo "$PSI_MS_OBO" --obo "$UO_OBO" --obo cv/mzpeak.obo \
  --obo "$IMS_OBO" --deep-signal --jobs 4
```

When a spectrum contains several precursor selections and one has zero or multiple selected
ions, the converter records each ion's zero-based precursor row ordinal within that spectrum
in the mapped `opt_mzpeakconverter_precursor_ordinal` selected-ion column. This retains the
source's grouping and order when selections have the same parent, have no parent, or lose their
parents during filtering. ZIP archives with no such ions omit the extension column and its mapping. The standard `selected_ion_index` separately identifies each selected
ion within the table. The converter consumes the ordinal when reconstructing the precursor
hierarchy and emits the ordinary mzML selected-ion lists. For archives without the ordinal,
unique parent references determine ownership and repeated references use row order when group
sizes agree. Unequal groups of selections sharing a parent may lack enough information to recover
the original ownership.

An explicit zero selected-ion intensity from mzML is stored as a numeric zero. An unstated
intensity is stored as null and omitted on mzML export.

## Testing the unmodified Rust reference implementation

With a clean HUPO-PSI reference checkout at `d094bc2456a1035ee5ddb4b6c979e9e650b2509b` and the release converter built, run the comparison on the upstream `small.mzML` acquisition. The script builds the upstream writer and links a small mzML export adapter to the exact Rust libraries Cargo selected. The eight cases cover four upstream writing modes and four converter modes. Each case compares native IDs, point counts and ordered primary-array fingerprints for spectra and chromatograms through both readers. The converter's lossless output also compares directly to the original.

```sh
python -m pip install numpy lxml
python tests/upstream_reference_e2e.py --reference /path/to/HUPO-PSI-mzPeak \
  --converter target/release/mzpeak-convert --target /tmp/mzpeak-reference-target \
  --output /tmp/mzpeak-reference-comparison
```

The strict comparison includes nonstandard telemetry array labels and units. On the
pinned upstream release it reports one TIC metadata difference in each of the four
upstream-written files and exits 1. Read the physical Parquet descriptor and its 48
integer MS levels alongside both exports to identify which reader preserved the source
values, label and unit. The physical check uses PyArrow and retains the strict result.

```sh
python -m pip install pyarrow
python tests/upstream_reference_telemetry.py . /tmp/mzpeak-reference-comparison target/release/mzpeak-convert
```
