# Dependency review

Upstream releases and Git revisions were checked on 2026-11-28. The reference import used `d094bc2456a1035ee5ddb4b6c979e9e650b2509b`, which was the main-branch head at both the HUPO-PSI and historical `mobiusklein` repository URLs. [Reference provenance and test instructions](REFERENCE-VENDOR.md)

## Direct dependencies resolved by the converter

Versions come from the root `Cargo.lock`. Use `cargo tree --offline --locked --depth 1 --target all` to reproduce the direct set once Cargo's registry cache contains the locked dependencies. `Cargo.lock` includes both the production and test graph.

| Crate | Before | Refreshed |
| --- | --- | --- |
| `anyhow` | 1.0.104 | 1.0.105 |
| `arrow` | 60.2.0 | 60.2.0 |
| `bytes` | 1.12.1 | 1.12.2 |
| `cfb` | 0.14.0 | 0.16.0 |
| `chrono` | 0.4.45 | 0.4.45 |
| `clap` | 4.6.7 | 4.6.10 |
| `env_logger` | 0.11.11 | 0.11.12 |
| `flate2` | 1.1.10 | 1.1.11 |
| `hex` (tests) | — | 0.4.3 |
| `libloading` | 0.8.9 | 0.8.9 |
| `log` | 0.4.34 | 0.4.35 |
| `md-5` | 0.10.6 | 0.11.0 |
| `mzdata` | 0.67.1 | 0.68.0 |
| `mzpeak_prototyping` | 0.1.0 | 0.1.0 |
| `mzpeaks` | 1.0.9 | 1.0.9 |
| `netcorehost` (Windows) | 0.18.0 | 0.18.0 |
| `parquet` | 60.2.0 | 60.2.0 |
| `quick-xml` | 0.41.0 | 0.41.0 |
| `rayon` | 1.12.0 | 1.12.0 |
| `rusqlite` | 0.31.0 | 0.31.0 |
| `serde` | 1.0.229 | 1.0.229 |
| `serde_json` | 1.0.151 | 1.0.154 |
| `serde_yaml` | 0.9.34+deprecated | 0.9.34+deprecated |
| `sha1` | 0.10.7 | 0.11.0 |
| `sha2` | 0.10.9 | 0.11.2 |
| `thermorawfilereader` | 0.7.2 | 0.8.0 |
| `tiff` | 0.11.3 | 0.11.3 |
| `timsrust` | 0.4.1 | 0.4.1 |
| `zip` | 4.1.0 | 4.6.1 |
| `zstd` | 0.12.4 | 0.13.6 |

The Thermo spectrum and trailer readers now resolve to one `thermorawfilereader` 0.8.0 and one `dotnetrawfilereader-sys` 0.8.1. Previously the reader graph combined wrapper versions 0.7.2 and 0.8.0 with two independent .NET bundles. Disabling timsrust's unused miniTDF feature removed Arrow/Parquet 42.0.0. Converter and reference now share Arrow/Parquet 60.2.0. The standalone signature-verification example compiles with CMS 0.2.3, ed25519 3.0.0, ed25519-dalek 3.0.0 and const-oid 0.9.6 from the standalone lock. Its cryptographic status covers signature verification against the supplied key and leaves certificate-chain trust validation to a separate step.

## Independent implementations used for comparison

The tested revisions matched their public default-branch heads on 2026-11-28. The release review distinguishes these comparison tools from the libraries linked into the converter.

| Implementation | Revision or released version | Role in the review |
|---|---|---|
| [HUPO-PSI mzPeak](https://github.com/HUPO-PSI/mzPeak/tree/d094bc2456a1035ee5ddb4b6c979e9e650b2509b) | `d094bc2` | Vendored Rust base, independent unmodified Rust reader/writer, Python reference reader |
| [mzPeak.NET](https://github.com/HUPO-PSI/mzPeak.NET/tree/a4c810f1a2acab508570f6c3a7047d91a5d5bc26) | `a4c810f` | Reads converter output and supplies independently written point and chunk archives |
| [mzPeakJ](https://github.com/okohlbacher/mzPeakJ/tree/fb4724fb2b9fe4e552e4b4d4dddc4a594998d602) | 0.13.0, `fb4724f` | Reads mirror outputs and supplies plain and Numpress SLOF archives |
| [OpenMS C++ mzpeak](https://github.com/OpenMS/mzpeak/tree/abba6126976cd260cb46fe41b6d4c082420a19d2) | `abba612` | Tests discovery and numerical interchange with the C++ implementation. The separate installed mirror FileConverter executable is identified by its own SHA-256 in each receipt |
| [mzPeakValidator](https://github.com/okohlbacher/mzPeakValidator/releases/tag/v0.9.25) | 0.9.25, `6fa62da` | Runs both its released validation profile and a diagnostic overlay using the Draft 6 schemas and vocabularies |

## Version decisions

- Arrow, Parquet, mzpeaks and TIFF were already on their latest stable releases. Arrow and Parquet stay matched across the converter and reference writer so that schema and batch types are shared.
- `quick-xml` 0.41, timsrust 0.4.1, rusqlite 0.31 and zstd 0.13 satisfy mzdata's current dependency requirements. The Bruker paths share timsrust's calibration types, one bundled SQLite native library and the zstd API for native TSF decode. The latest rusqlite 0.43 also requires Rust 1.89. The `zstd` 0.14 crate remains transitive through other codecs.
- The `thermorawfilereader` 0.8.1 wrapper cannot be unified with mzdata's exact 0.8.0 dependency. Its 0.8.1 native binding is semver-compatible and already selected. `netcorehost` 0.18 supports shared Windows hosting with the Thermo stack. A move to 0.22 would require validating the native SDK paths with two hosting versions.
- ZIP 4.6.1 is the latest stable 4.x release. The 9.7.3 trial introduced fallible name and data-offset APIs across the archive reader, rewrite and tests. Releases 9.8 and later also raise the Rust floor to 1.89. A build-only `zip` 6.0.0 remains in the graph through `nethost-sys`.
- `libloading` 0.8.9 remains the newest patch of its current line. The Linux and Windows vendor SDK paths that use it require native runtime testing before a 0.9 migration. `serde_yaml` 0.9.34+deprecated is the latest release of that crate.

## mzdata 0.68.0 provenance and compatibility

The releases API lists 0.68.0 as the latest stable mzdata. The checked release points to `bc286f4fbcfc86945375c5699b440e98b28f17ae`, while the upstream main branch was `1c03a6f9710227e3d08ac188172fc3a54089bf2e`. The crates.io archive is the source of truth for the vendored release because its packaging metadata records a dirty checkout. [SHA-256 and local source changes](../vendor/mzdata/MZPEAK-PATCH.md)

- The new mzML spectrum/chromatogram dispatch table omits `product` and `productList` in both the release and checked main branch. The local patch restores those mappings. The group-reference handler also now reads the Q3 target from a product isolation window the same way it reads an inline value. mzML header metadata uses a separate dispatcher. [PSI mzML 1.1 schema](https://github.com/HUPO-PSI/mzML/blob/master/schema/schema_1.1/mzML1.1.0.xsd)
- The new strict path-based imzML open started propagating missing sidecar checksum declarations as errors. Seven fidelity tests using historical imzML metadata exposed the change. The patch keeps UUID and checksum declarations optional, preserves them when present, and retains I/O and index error propagation. On a truncated sidecar the converter reports its length and the stated UUID even if the reader fails before the normal check.
- `MassSpectrometryRun` gained native parameters. The reference adapter accepts legacy archive metadata with no parameter list, reads both default instrument field names, and transfers the new parameters in both directions. The existing pixel-size and scan-settings tests exercise mzML export from rewritten archives.
- mzdata 0.68.0 corrected the indexed mzML SHA-1. The checksum test hashes the actual bytes through the opening checksum tag for both the original writer output and the converter-adjusted index.

- mzdata 0.68 emits the TDF PASEF scan-window bounds under MS:1003437 and MS:1003438. The TDF adapter recognizes the new terms, orders the original limits and applies the source calibration. The compact and noncompact paths are compared against the same real acquisition.
- mzdata’s unit-to-parameter helper spells hertz and dalton accessions without the required leading zeros. The converter uses numeric CURIE identity for these known units and preserves literal IDs for custom units. A second defect allowed the advisory XML unit name to override an accession. Checks cover both attribute orders and inline and grouped time arrays. The wire regressions exercise both formats.

- mzdata's in-memory observation model does not retain all mzML processing scopes by itself. The converter and vendored writer now recover entity and array scopes from the XML, including centroid arrays, preserve literal user annotations and write the standard processing references. The release evidence includes a genuine RC10 file and tests against the pinned HUPO-PSI mzML schemas.
- With Arrow/Parquet 60.2, a logical text column can arrive as a string view or a dictionary of UTF-8 values. A rewrite using a comparison limited to two string array types left a redundant run-default processing ID in both. Two independently constructed REQUIRED columns now become nullable, preserve their field metadata and keep a distinct ID through mzML export. [Physical encoding regression](../tests/processing_field_types_e2e.py)

## Licensed readers tested on Windows

Instrument SDKs are loaded at runtime. Their file versions and hashes identify a different part of the conversion path from the Rust dependency lockfile. The reviewed installation used ProteoWizard 3.0.26175, revision `31fd1ca`. The package includes the converter and its project-built glue. The SDKs came from the licensed Windows installation.

| Runtime file | Version tested | SHA-256 |
|---|---|---|
| ProteoWizard `msconvert.exe` | 3.0.26175 | `0ecaa860301feaaad48be87d48d0874a30adcc88fe5f89429b03f8c7ddde1b1d` |
| Shimadzu `IoModule.dll` | 5.0.0.0 | `2c31c6e7edb5d75d9898422332c0bafdc18e33deb2f3bf615367b3fd0307f312` |
| SCIEX `Clearcore2.Data.dll` | 3.0.0.0 | `f430fe57af81d2e32b3aa384a504782d6818511e81190fa386f42070b67fe2fa` |
| Agilent `MassSpecDataReader.dll` | 10.0.1.10305 | `156d11b29ee5f0684370c7e9bd31502e58e0633446bd7673d32fb8a4a1bcbb1a` |

The Windows `sdk-provenance.json` records the companion DLLs and their version metadata. The Windows ProteoWizard conversions used the executable above. The independent IBMI OpenMS comparisons use their own pinned FileConverter executable. [Vendor loading and deployment](PLATFORM_SUPPORT.md)

## Verification

- Rebuilt the baseline `8471874` converter immediately before testing it. Its 411 unit tests passed, with six fixture-dependent tests ignored. The pixel-size export, short-sidecar diagnostic, product decoding and checksum checks all passed at that baseline.
- The combined refresh passed 702 tests on arm64 macOS using stable Rust with serial test execution, with 21 ignored. This includes 411 unit tests and integration suites for archive finalization, chromatograms, scan settings, spectrum products, fidelity, filtering and a real 48-spectrum Thermo RAW fixture. Focused follow-up checks passed for grouped SRM targets, legacy local acquisition clocks, and sidecars without a stated UUID or checksum. The Thermo test exercised spectra, trailer ordinals and the vendor status log through the installed .NET 11 runtime.
- On arm64 macOS, Rust 1.88.0 passed the locked root `cargo check --tests` and standalone `cargo check --all-targets --features verification,thermo`. Locked `cargo metadata --filter-platform` found no declared Rust requirement above 1.88 for arm64 macOS, x86-64 Linux and x86-64 Windows. This platform metadata check confirms dependency resolution. This initial dependency check ran on macOS. The final candidate also has separate Linux and Windows executable, acquisition and SDK receipts in the release review.
- `tests/zip_finalization.py` exercised three write limits through the CLI, including a central-directory write failure. Each invocation returned an error, preserved the previous archive byte-for-byte and removed its temporary output.

The frozen release passed 727 regular Rust tests on IBMI Linux, 716 on arm64 macOS and
720 on x86-64 Windows. The Linux supplementary run passed 748 tests, and macOS
reported 21 supplementary passes plus 142 vendored-library passes. Two macOS
supplementary functions require Windows lane pairs and returned early. Rust 1.88.0
checked both the converter and standalone reference crate on macOS. The locked
CycloneDX bill of materials contains 404 components. The [release report](DRAFT6-RESULTS.md)
records the independent implementations' differences and the licensed Windows runs.
