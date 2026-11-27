# Draft 6 conformance plan

Baseline: mzPeakConverter 0.18.0 (c4db6fc). Target: [HUPO-PSI mzPeak 0.9 Draft 6 at d62f97c](https://github.com/HUPO-PSI/mzPeak-specification/tree/d62f97c11f49eb1841149f390c56d49324c3e5d4). Treat the current JSON schemas, physical Parquet requirements and semantic requirements as independent checks. The 0.9.25 validator uses an earlier profile.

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
