# Upstream issue drafts (not posted)

## mzdata (mobiusklein/mzdata) — 0.67.2+: mzML `<product>` / `<productList>` are no longer parsed

Since 0.67.2 ("Add phf to reduce string matching"), `MZML_TAGS_TO_STATE` in
`src/io/mzml/reading_shared.rs` has no entries for `product` and `productList`. The start-element
dispatch reaches `MzMLParserState::Product` only through that table, so `new_product()` is never
called and a product's `<isolationWindow>` is parsed into the precursor's window.

Reproduce: ProteoWizard's `tiny.pwiz.1.1.mzML`, chromatogram `sic`: precursor isolation window target
456.7, product 678.9. 0.67.1 reads precursor 456.7; 0.67.4 reads 678.9 and no product.
Suggested fix: add `b"product" => MzMLParserState::Product` and `b"productList" => MzMLParserState::ProductList`
to the table (and a regression test on tiny.pwiz.1.1).

## mzdata — 0.67.3: imzML without an `.ibd` checksum cannot be opened

#69 ("Return imzML opening errors") made the existing metadata validation fatal: an imzML whose
`fileContent` states none of IMS:1000090/91/92 now fails with "Missing required imzML IBD checksum".
Many files state none, the imzML reference examples (`Example_Continuous`, `Example_Processed`) and 9
of 14 imzML in our corpus among them; the checksum is not verified by the reader either
(`// TODO check that the checksum matches`). Suggest: warn, keep `ibd_checksum = None`.

## mzpeak_prototyping — 6341add: `MassSpectrometryRun`

1. `parameters: Vec<MetaParam>` has no `#[serde(default)]`: a run block written without the key
   (every archive before 6341add, the repository's own test files included) fails to deserialise,
   and `FileIndex::as_file_metadata` returns `Err` for the whole index, so a caller loses every
   file-level metadata.
2. The field was renamed `default_instrument_configuration_id` with `alias = "default_instrument_id"`
   only, so it SERIALISES under the new name; the spec's run block (`docs/archive/ms_run.md`) still
   requires `default_instrument_id`. Suggest `rename = "default_instrument_id"` plus the alias.

## mzpeak_prototyping — grid fit error check is signed

`GridPolicy::fit_model` / `fit_model_uniform` take `max` over `model.error(...)`, which is signed
(`(v - vt) / v`): a fit whose values all round DOWN passes any tolerance. Use `abs()`.

## mzpeak_prototyping — proposal: `LinearGrid::fit_relative(values, ppm)`

The coarsest linear grid within a relative budget: intercept = smallest value `b`, step
`2·b·ppm·1e-6`; every value then moves by at most ppm of itself. ~15 lines; used by a linear
`GridPolicy` with a `Tolerance::PPM` tolerance. Gives the smallest indices the budget allows
(upstream's uniform fit uses 1/1000 of the median spacing, finer than a 0.01 ppm budget needs).
