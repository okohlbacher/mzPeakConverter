# mzdata 0.68.0 source patch

The Rust sources are from the crates.io [mzdata 0.68.0 release](https://crates.io/crates/mzdata/0.68.0), under Apache-2.0. The published package reports tag `v0.68.0` revision `bc286f4fbcfc86945375c5699b440e98b28f17ae` with a dirty checkout. The `.crate` SHA-256 is `2a19eddf13423e487c44d537db1bc31fa42774480925e3fda8864d52ba096d21`. The vendor directory includes the manifest's build targets and the tutorials included by the library.

The normalized and original manifests carry the upstream Thermo dependency update to `thermorawfilereader =0.8.1`. The converter pins the same version so spectrum and trailer reads share one wrapper. The published 0.8.1 archive has identical Rust sources and features to 0.8.0 and raises its native binding requirement to `dotnetrawfilereader-sys` 0.8.1, the binding already selected by the previous lock. Its crate SHA-256 is `64b18fba815ca28f310c482aac6f44a443cbe9ec0e099917a58af55818dbfc75`. [Upstream mzdata pin update](https://github.com/mobiusklein/mzdata/commit/7c08a9a2f35a0796b17bcf8e6c5d1e9f61ecb904) · [Published wrapper](https://crates.io/crates/thermorawfilereader/0.8.1)

The 0.68.0 reader replaced its spectrum and chromatogram element dispatch with a shared lookup table. Comparing the 0.67.1 start and end handlers against this table identifies two missing element names. As a result an mzML product and its isolation window disappear on read. The header parser has a separate dispatcher. This patch restores the two mappings in `src/io/mzml/reading_shared.rs`.

```diff
     b"precursorList" => MzMLParserState::PrecursorList,
+    b"productList" => MzMLParserState::ProductList,
+    b"product" => MzMLParserState::Product,
```

A separate, older mzML bug affected isolation windows defined through a referenceable parameter group. The group handler in `src/io/mzml/reader.rs` now routes `ProductIsolationWindow` to the same product handler used for inline parameters. The SRM integration fixture checks both Q1 and Q3 targets supplied through groups.

The 0.68.0 path-based imzML reader also began propagating errors for absent sidecar UUID and checksum declarations. We retain those fields as optional in the imzML header parser. If a field is present the converter checks it, and metadata parsing, file opening and indexing still propagate I/O errors. See the retained diff in `src/io/imzml/reader.rs`.

The mzML writer serializes known units from their typed CURIEs, preserving canonical padding for hertz and dalton. Both reader paths resolve unit accessions by numeric CURIE, accepting canonical and older short forms. A recognized accession takes precedence over an advisory unit name regardless of XML attribute order, including in referenceable parameter groups. Literal accessions carried as application metadata keep their original representation.

In `src/io/mzml/writer.rs`, `MzMLWriterType` translates the converter's internal entity processing marker into the standard spectrum or chromatogram `dataProcessingRef` attribute. Array attributes are compared with the containing entity's processing scope before falling back to the actual XML list default. The converter's ASCII array writer uses the same decision. `MzMLSpectrumBuilder` in `src/io/mzml/reader.rs` leaves omitted array references implicit so the exporter can distinguish them from explicit references to the old list's pipeline. The direct mzML lane and archive import both restore these scopes from XML. Literal user parameters that match internal names are quoted during import and restored during mzML writing. The converter recognizes older compatibility markers only for the Draft 6 prereleases that wrote them, using the declaring software record and the source's generated default processing pipeline. An explicit standard reference always has precedence.

Remove the Cargo patch when an mzdata release passes the converter's inline and grouped product, mzML unit and imzML fidelity regressions.
