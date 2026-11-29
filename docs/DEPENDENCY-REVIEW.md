# Dependency review

Upstream releases and Git revisions were checked on 2026-11-28 and again on 2026-11-29 for RC13. The reference import used `d094bc2456a1035ee5ddb4b6c979e9e650b2509b`, which was the main-branch head at both the HUPO-PSI and historical `mobiusklein` repository URLs. [Reference provenance and test instructions](REFERENCE-VENDOR.md)

## Direct dependencies resolved by the converter

The columns compare the original 0.18.0 release (`c4db6fc`), RC11 and RC12. Each version comes from the converter's root lockfile. The last column is the highest stable, non-yanked release in the crates.io index on 2026-11-28. RC12 updates 18 of the original 29 direct dependency versions and adds one test dependency. The vendored reference crate keeps its upstream package version across the 31-commit source update. [Upstream comparison](https://github.com/HUPO-PSI/mzPeak/compare/eb08ba054645421080940f1dbe6b0c8b5b0f2274...d094bc2456a1035ee5ddb4b6c979e9e650b2509b)

| Crate | 0.18.0 | RC11 | RC12 | Upstream |
|---|---|---|---|---|
| `anyhow` | 1.0.104 | 1.0.105 | 1.0.105 | 1.0.105 |
| `arrow` | 59.1.0 | 60.2.0 | 60.2.0 | 60.2.0 |
| `bytes` | 1.12.1 | 1.12.2 | 1.12.2 | 1.12.2 |
| `cfb` | 0.14.0 | 0.16.0 | 0.16.0 | 0.16.0 |
| `chrono` | 0.4.45 | 0.4.45 | 0.4.45 | 0.4.45 |
| `clap` | 4.6.7 | 4.6.10 | 4.6.10 | 4.6.10 |
| `env_logger` | 0.11.11 | 0.11.12 | 0.11.12 | 0.11.12 |
| `flate2` | 1.1.10 | 1.1.11 | 1.1.11 | 1.1.11 |
| `hex` (tests) | — | 0.4.3 | 0.4.3 | 0.4.3 |
| `libloading` | 0.8.9 | 0.8.9 | 0.9.1 | 0.9.1 |
| `log` | 0.4.34 | 0.4.35 | 0.4.35 | 0.4.35 |
| `md-5` | 0.10.6 | 0.11.0 | 0.11.0 | 0.11.0 |
| `mzdata` | 0.67.1 | 0.68.0 | 0.68.0 | 0.68.0 |
| `mzpeak_prototyping` | 0.1.0 | 0.1.0 | 0.1.0 | Git `d094bc2` |
| `mzpeaks` | 1.0.9 | 1.0.9 | 1.0.9 | 1.0.9 |
| `netcorehost` (Windows) | 0.18.0 | 0.18.0 | 0.18.0 | 0.22.0 |
| `parquet` | 59.1.0 | 60.2.0 | 60.2.0 | 60.2.0 |
| `quick-xml` | 0.41.0 | 0.41.0 | 0.41.0 | 0.42.0 |
| `rayon` | 1.12.0 | 1.12.0 | 1.12.0 | 1.12.0 |
| `rusqlite` | 0.31.0 | 0.31.0 | 0.31.0 | 0.43.0 |
| `serde` | 1.0.229 | 1.0.229 | 1.0.229 | 1.0.229 |
| `serde_json` | 1.0.151 | 1.0.154 | 1.0.154 | 1.0.154 |
| `serde_yaml` | 0.9.34+deprecated | 0.9.34+deprecated | 0.9.34+deprecated | 0.9.34+deprecated |
| `sha1` | 0.10.7 | 0.11.0 | 0.11.0 | 0.11.0 |
| `sha2` | 0.10.9 | 0.11.2 | 0.11.2 | 0.11.2 |
| `thermorawfilereader` | 0.7.2 | 0.8.0 | 0.8.1 | 0.8.2 (taken in RC13) |
| `tiff` | 0.11.3 | 0.11.3 | 0.11.3 | 0.11.3 |
| `timsrust` | 0.4.1 | 0.4.1 | 0.4.1 | 0.6.8 |
| `zip` | 4.1.0 | 4.6.1 | 4.6.1 | 9.9.0 |
| `zstd` | 0.12.4 | 0.13.6 | 0.13.6 | 0.14.5 |

The Thermo spectrum and trailer readers resolve to one `thermorawfilereader` 0.8.1 and one `dotnetrawfilereader-sys` 0.8.1. Previously the reader graph combined wrapper versions 0.7.2 and 0.8.0 with two independent .NET bundles. The standalone signature-verification example compiles with CMS 0.2.3, ed25519 3.0.0, ed25519-dalek 3.0.0 and const-oid 0.9.6 from the standalone lock. Its cryptographic status covers signature verification against the supplied key and leaves certificate-chain trust validation to a separate step.

Relative to RC11, ten dependency packages changed version in the root lock, including the two direct updates. Nineteen changed in the standalone reference lock, which also selects the optional async, TLS and verification dependencies. After the refresh, `cargo +1.88.0 update --locked --dry-run` reported zero package changes for each manifest. The root lock resolves 405 packages including the application. Its CycloneDX inventory lists 404 dependency components. [Converter lock](../Cargo.lock) · [Standalone reference lock](../vendor/mzpeak_prototyping/Cargo.lock)

The standalone lock updates webpki-root-certs from 1.0.9 to 1.0.12. The affected version could trust distrusted emSign intermediates. The advisory identifies 1.0.10 as the first fixed 1.x release. This package enters the standalone reference through the Android TLS verifier on the optional async path. The converter root lock has no such dependency. [RustSec advisory RUSTSEC-2026-0383](https://rustsec.org/advisories/RUSTSEC-2026-0383.html)

## Independent implementations used for comparison in RC11

The tested revisions matched their public default-branch heads on 2026-11-28. The release review distinguishes these comparison tools from the libraries linked into the converter.

| Implementation | Revision or released version | Role in the review |
|---|---|---|
| [HUPO-PSI mzPeak](https://github.com/HUPO-PSI/mzPeak/tree/d094bc2456a1035ee5ddb4b6c979e9e650b2509b) | `d094bc2` | Vendored Rust base, independent unmodified Rust reader/writer, Python reference reader |
| [mzPeak.NET](https://github.com/HUPO-PSI/mzPeak.NET/tree/a4c810f1a2acab508570f6c3a7047d91a5d5bc26) | `a4c810f` | Reads converter output and supplies independently written point and chunk archives |
| [mzPeakJ](https://github.com/okohlbacher/mzPeakJ/tree/fb4724fb2b9fe4e552e4b4d4dddc4a594998d602) | 0.13.0, `fb4724f` | Reads mirror outputs and supplies plain and Numpress SLOF archives |
| [OpenMS C++ mzpeak](https://github.com/OpenMS/mzpeak/tree/abba6126976cd260cb46fe41b6d4c082420a19d2) | `abba612` | Tests discovery and numerical interchange with the C++ implementation. The separate installed mirror FileConverter executable is identified by its own SHA-256 in each receipt |
| [mzPeakValidator](https://github.com/okohlbacher/mzPeakValidator/releases/tag/v0.9.25) | 0.9.25, `6fa62da` | Runs both its released validation profile and a diagnostic overlay using the Draft 6 schemas and vocabularies |

## Version decisions

- Arrow and Parquet moved together from 59.1.0 to 60.2.0. A second Parquet 42 stack disappeared when the TDF reader stopped enabling the unused miniTDF feature. The converter and vendored reference exchange the same Arrow batch types.
- The libloading 0.9.1 upgrade affects the Bruker BAF and timsdata SDK paths on Linux and Windows, and the Waters SDK on Windows. Version 0.9 changes filename and symbol argument traits and makes its error enum non-exhaustive. The converter passes paths and byte symbol names and preserves the error source. [Upstream changes](https://docs.rs/libloading/0.9.1/libloading/changelog/r0_9_0/index.html)
- Both readers now select Thermo wrapper 0.8.1. Comparing the 0.8.0 and 0.8.1 crate archives found identical Rust sources and features. The updated wrapper raises its minimum native binding version to 0.8.1, which RC11 already shipped. Vendored mzdata adopts the upstream pin change. [mzdata patch provenance](../vendor/mzdata/MZPEAK-PATCH.md)
- The Thermo stack requires netcorehost 0.18 and nethost-sys 0.7. An isolated Windows resolution with netcorehost 0.22 failed because its nethost-sys 0.8 and the older binding both declare the native link name `nethost`. Cargo permits one package for that name. [Cargo native library rule](https://doc.rust-lang.org/cargo/reference/resolver.html#links)
- quick-xml 0.42 uses UTF-8 names in place of byte slices. Updating both pins in isolation produced 221 compile errors in vendored mzdata. Its parser, the converter's historical-encoding handling and indexed mzML byte offsets need a coordinated migration. [quick-xml release](https://docs.rs/quick-xml/0.42.0/quick_xml/)
- Bruker conversion uses the same timsrust 0.4.1 calibration types and rusqlite 0.31 SQLite linkage as mzdata. The separate timsrust 0.6 API and rusqlite 0.43 need a coordinated reader migration. rusqlite 0.43 also requires Rust 1.89. The TSF decoder shares zstd 0.13.6 with timsrust, mzdata and ZIP. Parquet already uses zstd 0.14.5.
- ZIP 4.6.1 is the latest stable 4.x release. A 9.7.3 trial exposed fallible name and data-offset APIs across archive reads, rewrites and tests. ZIP 9.8 and later require Rust 1.89. A build-only ZIP 6.0.0 remains through nethost-sys. serde_yaml 0.9.34+deprecated is the final published release of that crate.

## mzdata 0.68.0 provenance and compatibility

The releases API lists 0.68.0 as the latest stable mzdata. The checked release points to `bc286f4fbcfc86945375c5699b440e98b28f17ae`, while the upstream main branch was `1c03a6f9710227e3d08ac188172fc3a54089bf2e`. The four commits on main declare unreleased 0.69.0, add a scan-settings reference field to the instrument model, and raise the Thermo pin. They contain no mzML parser or writer changes. RC12 takes the Thermo pin and keeps its tested scan-settings paths. [Upstream diff](https://github.com/mobiusklein/mzdata/compare/bc286f4fbcfc86945375c5699b440e98b28f17ae...1c03a6f9710227e3d08ac188172fc3a54089bf2e)

The crates.io archive is the source of truth for the vendored release because its packaging metadata records a dirty checkout. [SHA-256 and local source changes](../vendor/mzdata/MZPEAK-PATCH.md)

- The new mzML spectrum/chromatogram dispatch table omits `product` and `productList` in both the release and checked main branch. The local patch restores those mappings. The group-reference handler also now reads the Q3 target from a product isolation window the same way it reads an inline value. mzML header metadata uses a separate dispatcher. [PSI mzML 1.1 schema](https://github.com/HUPO-PSI/mzML/blob/master/schema/schema_1.1/mzML1.1.0.xsd)
- The new strict path-based imzML open started propagating missing sidecar checksum declarations as errors. Seven fidelity tests using historical imzML metadata exposed the change. The patch keeps UUID and checksum declarations optional, preserves them when present, and retains I/O and index error propagation. On a truncated sidecar the converter reports its length and the stated UUID even if the reader fails before the normal check.
- `MassSpectrometryRun` gained native parameters. The reference adapter accepts legacy archive metadata with no parameter list, reads both default instrument field names, and transfers the new parameters in both directions. The existing pixel-size and scan-settings tests exercise mzML export from rewritten archives.
- mzdata 0.68.0 corrected the indexed mzML SHA-1. The checksum test hashes the actual bytes through the opening checksum tag for both the original writer output and the converter-adjusted index.

- mzdata 0.68 emits the TDF PASEF scan-window bounds under MS:1003437 and MS:1003438. The TDF adapter recognizes the new terms, orders the original limits and applies the source calibration. The compact and noncompact paths are compared against the same real acquisition.
- mzdata’s unit-to-parameter helper spells hertz and dalton accessions without the required leading zeros. The converter uses numeric CURIE identity for these known units and preserves literal IDs for custom units. A second defect allowed the advisory XML unit name to override an accession. Checks cover both attribute orders and inline and grouped time arrays. The wire regressions exercise both formats.

- mzdata's in-memory observation model does not retain all mzML processing scopes by itself. The converter and vendored writer now recover entity and array scopes from the XML, including centroid arrays, preserve literal user annotations and write the standard processing references. The release evidence includes a genuine RC10 file and tests against the pinned HUPO-PSI mzML schemas.
- With Arrow/Parquet 60.2, a logical text column can arrive as a string view or a dictionary of UTF-8 values. A rewrite using a comparison limited to two string array types left a redundant run-default processing ID in both. Two independently constructed REQUIRED columns now become nullable, preserve their field metadata and keep a distinct ID through mzML export. [Physical encoding regression](../tests/processing_field_types_e2e.py)

## Specification and validation dependencies

The Draft 6 specification head remains `d62f97c`. PSI-MS 4.2.18 and the imzML imaging vocabulary file at `2c28b05` remain current. The Units of Measurement ontology has an October release. CI checks archives against the January release named in the writer's vocabulary declaration and the Draft 6 example, then repeats the same checks against October. October corrects the millidalton definition and identifies the replacement for an already obsolete micromole term. The independent Python gate uses PyArrow 26.0.1, pynumpress 0.1.5 and lxml 6.2.0. A clean environment exposed the missing lxml installation for the independent-reader tests. CI and the reproduction instructions now install it explicitly. The .NET Framework 4.8 reference-assemblies package in the Agilent glue remains at NuGet's latest 1.0.3. [Draft 6 vocabulary example](https://github.com/HUPO-PSI/mzPeak-specification/blob/d62f97c11f49eb1841149f390c56d49324c3e5d4/docs/archive/index-file.md) · [October unit ontology](https://github.com/bio-ontology-research-group/unit-ontology/releases/tag/v2026-10-12) · [Agilent build dependency](https://www.nuget.org/packages/Microsoft.NETFramework.ReferenceAssemblies/1.0.3)

## Licensed readers tested on Windows in RC11

Instrument SDKs are loaded at runtime. Their file versions and hashes identify a different part of the conversion path from the Rust dependency lockfile. The reviewed installation used ProteoWizard 3.0.26175, revision `31fd1ca`. The package includes the converter and its project-built glue. The SDKs came from the licensed Windows installation.

| Runtime file | Version tested | SHA-256 |
|---|---|---|
| ProteoWizard `msconvert.exe` | 3.0.26175 | `0ecaa860301feaaad48be87d48d0874a30adcc88fe5f89429b03f8c7ddde1b1d` |
| Shimadzu `IoModule.dll` | 5.0.0.0 | `2c31c6e7edb5d75d9898422332c0bafdc18e33deb2f3bf615367b3fd0307f312` |
| SCIEX `Clearcore2.Data.dll` | 3.0.0.0 | `f430fe57af81d2e32b3aa384a504782d6818511e81190fa386f42070b67fe2fa` |
| Agilent `MassSpecDataReader.dll` | 10.0.1.10305 | `156d11b29ee5f0684370c7e9bd31502e58e0633446bd7673d32fb8a4a1bcbb1a` |

The Windows `sdk-provenance.json` records the companion DLLs and their version metadata. The Windows ProteoWizard conversions used the executable above. The independent IBMI OpenMS comparisons use their own pinned FileConverter executable. [Vendor loading and deployment](PLATFORM_SUPPORT.md)

## Verification through RC11

- Rebuilt the baseline `8471874` converter immediately before testing it. Its 411 unit tests passed, with six fixture-dependent tests ignored. The pixel-size export, short-sidecar diagnostic, product decoding and checksum checks all passed at that baseline.
- The combined refresh passed 702 tests on arm64 macOS using stable Rust with serial test execution, with 21 ignored. This includes 411 unit tests and integration suites for archive finalization, chromatograms, scan settings, spectrum products, fidelity, filtering and a real 48-spectrum Thermo RAW fixture. Focused follow-up checks passed for grouped SRM targets, legacy local acquisition clocks, and sidecars without a stated UUID or checksum. The Thermo test exercised spectra, trailer ordinals and the vendor status log through the installed .NET 11 runtime.
- On arm64 macOS, Rust 1.88.0 passed the locked root `cargo check --tests` and standalone `cargo check --all-targets --features verification,thermo`. Locked `cargo metadata --filter-platform` found no declared Rust requirement above 1.88 for arm64 macOS, x86-64 Linux and x86-64 Windows. This platform metadata check confirms dependency resolution. This initial dependency check ran on macOS. The final candidate also has separate Linux and Windows executable, acquisition and SDK receipts in the release review.
- `tests/zip_finalization.py` exercised three write limits through the CLI, including a central-directory write failure. Each invocation returned an error, preserved the previous archive byte-for-byte and removed its temporary output.

The frozen RC11 release passed 727 regular Rust tests on IBMI Linux, 716 on arm64 macOS and
720 on x86-64 Windows. The Linux supplementary run passed 748 tests, and macOS
reported 21 supplementary passes plus 142 vendored-library passes. Two macOS
supplementary functions require Windows lane pairs and returned early. Rust 1.88.0
checked both the converter and standalone reference crate on macOS. The locked
CycloneDX bill of materials contains 404 components. The [release report](DRAFT6-RESULTS.md)
records the independent implementations' differences and the licensed Windows runs.

## RC12 verification

The frozen production source is `60f91c0738f9899f95eef2727d977fb1cfcddcb0`. The converter lock SHA-256 is `7f4fbfbd32125eefb606bab32fa7c86501562ef9fcf26a64f87b81a37bb593f8`. The standalone lock SHA-256 is `94a8e8b278cc5d39373541b005cace37c8b8c1c2c99e6ba91a188795531e971e`.

- Rust 1.88.0 checked all targets of both crates on arm64 macOS, including the standalone `verification,thermo` features. Its standalone library passed all 142 tests with the pinned HUPO-PSI fixtures. The signature example accepted a valid fixture and rejected the one-byte segment shift. Cargo resolved the six x86-64 and arm64 Linux, macOS and Windows target graphs within the declared compiler floor. Native execution was tested on three of those targets.
- On macOS the release suite passed 716 tests. All 21 supplementary test functions returned success, including two Windows-only comparisons that returned early. An independent mzML whose source SHA-1 matches the 48-scan Thermo RAW confirmed every MS level and native ID. The RC11 and RC12 archives agreed on every Arrow value in all 13 Parquet tables, including 1,248 vendor trailer rows and 3,335 status rows. The CI regression checks all 48 MS levels. [Thermo regression](../tests/thermo_raw.rs) · [Source mzML](https://github.com/mobiusklein/mzdata/blob/bc286f4fbcfc86945375c5699b440e98b28f17ae/test/data/small.mzML)
- The independent Python suites passed 85 tests. Three injected ZIP failures preserved the previous archive. For each of the two UO releases, three fresh point, chunked and imaging archives passed the Draft 6 gate with zero errors, warnings or unchecked items. CI also verifies the exact UO declaration in freshly written metadata. These passes check accessions and ancestry for the exercised data. The changes to ontology definitions were inspected in the original OBO files.
- RC12 reopened four independent upstream Rust archives and four RC11-written archives. All 49 entities in each retained the same decoded fingerprints as on RC11. The primary arrays and IDs matched the independent reader in all eight. Strict comparison across all array roles still exposes the upstream TIC annotation difference in the four upstream-written archives. Two historical archives from the supplied converter checkout were also replayed against their original imaging and wavelength sources. [Historical examples](LOCAL-EXAMPLES.md)

The [release report](DRAFT6-RESULTS.md) records the IBMI PXD mirror and Windows SDK comparisons. Its RC11 sections retain the larger public-archive and independent-reader campaign for that specific candidate.

## RC13 upstream refresh

On 2026-11-29, HUPO-PSI mzPeak (`d094bc2`), the Draft 6 specification (`d62f97c`), mzPeak.NET (`a4c810f`), mzPeakJ (0.13.0, `fb4724f`), OpenMS mzpeak (`abba612`) and mzPeakValidator (0.9.25) were still at the revisions RC12 used. mzdata 0.68.0 is still the latest release. Its main branch gained one commit, `d71fba6`, and `thermorawfilereader` published 0.8.2. RC13 takes both:

- `thermorawfilereader` and `dotnetrawfilereader-sys` 0.8.2 (crate SHA-256 `628518f7…` and `8f641339…`). The Rust sources and features are unchanged. The rebuilt native `librawfilereader.dll` keeps a trailer label's last character unless it is a colon. It also stops a supplemental-activation crash on scans without an earlier reaction and reports non-positive resolution as missing. [Upstream fixes](https://github.com/mobiusklein/thermorawfilereader.rs/compare/6c0c7e22bcd1d17c3f787016881c8783861c68be...8f86f27b616d67ee4bac2b0736fe8a9fcb377725)
- mzdata `d71fba6` in vendored `src/io/thermo/reader.rs`: trailer values are trimmed, blank values skipped, and zero sentinels compared numerically. [Upstream fix](https://github.com/mobiusklein/mzdata/commit/d71fba62b55c03b1152e1983717c2ede7e676a38) · [Patch notes](../vendor/mzdata/MZPEAK-PATCH.md)
- Standalone reference lock: `ipnet` 2.12.3. Both lockfiles then report no further compatible updates on Rust 1.88. Converter lock SHA-256 `bd0606e2c1ec890dfd20be16b67a9eb1aa1c88b8e1a40068df628f9846eab260`, standalone lock `a698718a012b623b0be9e3ebdf892574dc3ee57f0f20615d42c70842267ec97d`.

The held versions and their reasons from the RC12 review are unchanged (`quick-xml` 0.42, `netcorehost` 0.22, timsrust 0.6, rusqlite 0.43).

### RC13 Linux recheck

The frozen source `c3de200` was built on IBMI dax with `cargo build --release --locked`. Binary SHA-256 is `14cca9250ad43165a9e41ca694e2fdc0e82a515ad3574c5030824bd2e350cf96`.

- The Rust suite passed 748 tests with `--include-ignored`.
- The 31 pinned mirror inputs gave 30 full round trips and the expected rejection of the damaged Thermo RAW. All 90 Draft 6 gates passed with zero errors, warnings and unchecked items, across 241,677 spectra.
- Against RC12, the 14 mzML, four TDF and four of the 12 readable Thermo cases differ only in the version string and the SHA-1 of the source archive that follows from it.
- Eight Thermo cases differ in content, and only in the spectrum `parameters` column and the mzML user parameters exported from it. Peaks, arrays, precursors, activation and resolution are unchanged. The fix dropped zero `Monoisotopic M/Z` sentinels such as `0.00` (13 to 8,007 spectra per run). In PXD033100 and PXD071075 it also dropped blank `HCD Energy` values and parsed padded ones as numbers. In those two runs the verbatim `vendor_scan_trailers` facet now keeps the vendor's `\x01` section-marker label, which 0.8.1 truncated to an empty string.
- No scan in this corpus reaches the supplemental-activation or non-positive-resolution paths.
- On arm64 macOS, locked `cargo test --release` of the same source passed 716 tests with 21 ignored, the same totals as RC12.

Receipts are under `target/ibmi-release/rc13-linux/` (`evidence/rc12-vs-rc13-mirror.json`, `evidence/thermo-column-diff.json`). Raw outputs are at `/scratch/kohlbach/mzpc-d6-rc13-20261129` on dax. The Windows SDK lanes, independent readers and the 61-archive public campaign were not rerun. RC13 changes neither the non-Thermo readers nor the writer, and the changed .NET reader is the same file on Linux and Windows.
