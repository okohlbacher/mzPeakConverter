//! mzpeak-convert — single-command converter: mzML/imzML, Bruker `.d` (TDF/TSF/BAF), Thermo `.raw`,
//! and (Windows) Agilent/SciEX → mzPeak.
//!
//! `mzpeak-convert <input> [-o output] [options]`. With `--output` it converts; without it the input
//! is only inspected and reported. The conversion core wraps mzpeak_prototyping's reference writer
//! (`mzdata::MZReaderType` auto-detects format; the writer wiring — sampled data schema, metadata
//! copy, imaging presets, TDF ion-mobility — is reused), with native readers layered on for the
//! formats mzdata can't read (TSF/BAF, the lossless integer-TOF ims-compact path, Agilent/SciEX).
//! Vendor-SDK readers compile in per platform (see the cfg-gated modules below). See PLAN.md.

use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};

// Vendor-SDK readers compile in automatically on the platforms where the proprietary vendor
// libraries exist — Windows for Agilent (MHDAC), SciEX (Clearcore2) and Bruker BAF; Linux also for
// Bruker BAF. They load the vendor DLLs at runtime and report a clear error if absent. macOS has no
// vendor SDKs, so none are built there. The dead-code allowance is conditional, like the
// cross-platform-compiled readers below: where a module is built it must earn its keep, and a
// blanket `allow` on it hid real dead code on the platforms that compile it.
#[cfg(any(windows, target_os = "linux"))]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod bruker_baf;
// Bruker timsdata SDK reader (TDF + TSF) — same OS envelope as baf2sql (Win + Linux, no macOS).
#[cfg(any(windows, target_os = "linux"))]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod bruker_sdk;
mod pwiz_layout;
mod agl;
mod agilent_host;
mod sciex_run;
#[cfg(windows)]
#[cfg_attr(not(windows), allow(dead_code))]
mod agilent;
#[cfg(windows)]
#[cfg_attr(not(windows), allow(dead_code))]
mod sciex;
// Native Shimadzu `.lcd` via the Shimadzu.LabSolutions.IO managed DLL (netcorehost glue, like
// SciEX). Windows-runtime-only; the `convert_shimadzu` dispatch is `#[cfg(windows)]`.
#[cfg(windows)]
#[cfg_attr(not(windows), allow(dead_code))]
mod shimadzu;
// Exact sqrt-grid fit for Shimadzu profile axes; pure arithmetic, tested on every host.
#[cfg_attr(not(windows), allow(dead_code))]
mod shimadzu_grid;
// Vendor-neutral fixed-point m/z lattice (`k = round(m/z * scale)`): the detector, the per-spectrum
// guard, the `spectra_peaks` schema and the `mz_calibration` block. Used by the Shimadzu native lane
// (through `shimadzu_grid`, at 1e-9) and by the ordinary mzML/generic lane at the detected scale.
#[cfg_attr(not(windows), allow(dead_code))]
mod mz_lattice;
// libloading-based (cross-platform compile); only *runs* on Windows with the MassLynx DLLs, so the
// `convert_waters` dispatch stays `#[cfg(windows)]` and the reader is dead code off-Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod waters;
mod agilent_profile;
mod bruker_native;
mod bruker_tsf;
mod bruker_traces;
mod tof_grid;
mod tims_mobility;
mod thermo_status;
mod thermo_trailers;
mod thermo_isolation;
mod thermo_centroids;
mod run_metadata;
mod agilent_meta;
#[cfg_attr(not(windows), allow(dead_code))]
mod waters_meta;
#[cfg_attr(not(windows), allow(dead_code))]
mod shimadzu_meta;
mod vendor;
mod embed_aux;
mod filter;
mod encoding_prescan;
mod fidelity;
mod vendor_sqlite;
mod imaging;
mod bruker_maldi;
mod mzml_ascii;
mod mzml_contact;
mod mis_registration;
mod mzml_header;
mod mzml_index;
mod mzml_isolation;
mod mzml_refs;
mod mzml_unstated;
mod mzml_wavelength;
mod pwiz_id;

use arrow::datatypes::DataType;
use mzdata::curie;
use mzdata::io::MZReaderType;
use mzdata::meta::{
    DataProcessing, InstrumentConfiguration, ProcessingMethod, Software,
    SourceFile, custom_software_name,
};
// Used only inside `cfg(windows)` lanes (Shimadzu instrument components): unused on macOS, where
// removing the import broke the Windows build twice already.
#[cfg_attr(not(windows), allow(unused_imports))]
use mzdata::meta::{Component, ComponentType};
use mzdata::params::{ControlledVocabulary, Param, Unit};
use mzdata::prelude::*;
use mzdata::spectrum::bindata::BinaryArrayMap3D;
use mzdata::spectrum::{BinaryArrayMap, Chromatogram, ChromatogramDescription, ChromatogramType, MultiLayerSpectrum};
use mzdata::spectrum::bindata::{ArrayType, BinaryDataArrayType, DataArray};
use mzpeak_prototyping::archive::ZipArchiveWriter;
use mzpeak_prototyping::chunk_series::ChunkingStrategy;
use mzpeak_prototyping::writer::{
    AbstractMzPeakWriter, CustomBuilderFromParameter, DataColumnEncodings, MzPeakWriterBuilder,
    MzPeakWriterType,
};
use mzpeaks::{CentroidPeak, DeconvolutedPeak};
use parquet::basic::{Compression, ZstdLevel};

/// How many spectra the writer buffers before flushing a batch to Parquet. The vendored default is
/// 5000, which is fine for small spectra but pins gigabytes for large profile / ion-mobility spectra
/// (5000 × 100k points × ~16 B ≈ 8 GB) — the cause of the sweep OOMs. A few hundred keeps the
/// in-RAM buffer to a few hundred MB while the writer still streams row groups to disk. Override with
/// `$MZPC_BUFFER_SPECTRA`. (The ims-compact peak writer is separately point-bounded, so this only
/// governs the standard f64 paths.)
fn buffer_spectra() -> usize {
    std::env::var("MZPC_BUFFER_SPECTRA")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(256)
}

/// Read a boolean `MZPC_*` lever ONE way for every lever. `None` when the variable is unset;
/// `Some(false)` when it is set to an "off" spelling — empty, `0`, `false`, `no` (any case);
/// `Some(true)` for anything else. The three-way answer matters: a lever that defaults ON
/// (`MZPC_BYTE_PLANE_INTENSITY`) must treat "unset" as ON but "set to nothing" as OFF, and a lever
/// that defaults OFF must treat both as OFF. Before this each site spelt its own rule — one read
/// `var_os().is_some()`, so `MZPC_DUMP_IM_TABLE=` (empty) replaced a whole conversion — and the
/// spellings disagreed with each other and with the manual.
fn env_flag(name: &str) -> Option<bool> {
    let raw = std::env::var_os(name)?;
    let v = raw.to_string_lossy();
    let v = v.trim();
    Some(!(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("no")))
}

/// The index block that marks an archive `$MZPC_MAX_SPECTRA` truncated, so a partial archive is
/// detectable OFFLINE and not only from the WARN that scrolled past when it was written. `None`
/// when the run was not capped, or the cap did not bite (a cap of 1000 on a 500-spectrum file
/// converts everything). With no declared count to compare against, stopping exactly at the cap is
/// taken as truncation — the cap is a diagnostic lever and an honest "maybe partial" beats a silent
/// "complete".
fn partial_marker(input: &Path, cap: Option<usize>, written: usize) -> Option<(String, serde_json::Value)> {
    let n = cap?;
    let declared = declared_spectrum_count(input);
    let truncated = declared.map_or(written >= n, |d| d > written as u64);
    if !truncated {
        return None;
    }
    Some((
        "partial".to_string(),
        serde_json::json!({
            "partial": true,
            "max_spectra": n,
            "source_declared": declared,
            "spectra_written": written,
            "cause": "MZPC_MAX_SPECTRA",
        }),
    ))
}

/// Optional hard cap on how many spectra to convert (`$MZPC_MAX_SPECTRA`). Mainly for diagnostics /
/// quick cross-checks (e.g. the ion-mobility comparison only needs a handful of frames to cover the
/// full mobility axis), so a multi-GB run becomes seconds. `None` = convert everything. Every
/// mzPeak lane that honours the cap also writes the [`partial_marker`] index block when it bites.
/// `--sample N` (SciEX multi-sample WIFF), set once after argument parsing and read by the SciEX
/// lanes — the alternative was threading one more parameter through five conversion signatures.
static SCIEX_SAMPLE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();

fn sciex_sample() -> Option<u32> {
    SCIEX_SAMPLE.get().copied().flatten()
}

fn max_spectra() -> Option<usize> {
    let cap = std::env::var("MZPC_MAX_SPECTRA")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0);
    // Say it out loud, once. A capped archive is structurally valid, exits 0, and is
    // indistinguishable from a complete one — the cap also switches OFF `assert_source_complete`,
    // the check that otherwise refuses to write a partial archive. An inherited environment
    // variable must not be able to silently produce a truncated conversion.
    if let Some(n) = cap {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            log::warn!(
                "MZPC_MAX_SPECTRA={n} is set: this conversion STOPS after {n} spectra and the \
                 completeness check is disabled, so the archive is a PARTIAL one that still exits \
                 0. Unset it for a real conversion."
            );
        });
    }
    cap
}

/// The `--representation` choice, published once after CLI parsing. `convert_file` already carries
/// nine parameters and this one matters to exactly one vendor lane, so it travels out-of-band rather
/// than as a tenth argument threaded through every caller. Single-process, set-once, read-only after.
static REPRESENTATION: std::sync::OnceLock<RepresentationArg> = std::sync::OnceLock::new();

// Every reader that honours `--representation` (Shimadzu `.lcd`, Bruker BAF) is behind a `cfg`, so
// off those platforms this getter has no callers.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn representation() -> RepresentationArg {
    *REPRESENTATION.get().unwrap_or(&RepresentationArg::Both)
}

/// `--representation-levels`, published with [`REPRESENTATION`]: empty = every level.
static REPRESENTATION_LEVELS: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// The representation to read for a spectrum at `ms_level`: `--representation` on the levels
/// `--representation-levels` names (every level when it names none), the faithful `both` elsewhere.
fn representation_for(ms_level: u8) -> RepresentationArg {
    if representation_applies_to(ms_level) { representation() } else { RepresentationArg::Both }
}

/// Does `--representation` apply to a spectrum at `ms_level` (`--representation-levels`)?
fn representation_applies_to(ms_level: u8) -> bool {
    let levels = REPRESENTATION_LEVELS.get().map_or(&[][..], Vec::as_slice);
    levels.is_empty() || levels.contains(&ms_level)
}

/// Whether any level is read as centroids only or with its centroids (`both`): false only for
/// `--representation profile` on every level.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn representation_may_centroid() -> bool {
    representation() != RepresentationArg::Profile || REPRESENTATION_LEVELS.get().is_some_and(|l| !l.is_empty())
}

/// The `--no-mz-lattice` opt-out, published the same way and for the same reason as
/// [`REPRESENTATION`]. Default (unset) = the lattice is ON wherever the data is on one.
static NO_MZ_LATTICE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Is the fixed-point m/z lattice (see [`mz_lattice`]) allowed on this run? `--no-mz-lattice`
/// turns it off; `$MZPC_NO_MZ_LATTICE=1` does the same without touching the command line, which is
/// what the before/after byte-identity checks use on one and the same binary.
fn mz_lattice_enabled() -> bool {
    if *NO_MZ_LATTICE.get().unwrap_or(&false) {
        return false;
    }
    env_flag("MZPC_NO_MZ_LATTICE") != Some(true)
}

/// `--keep-zero-runs`, published the same way and for the same reason as [`NO_MZ_LATTICE`]: six
/// lanes build a writer, and the writer's second `build` argument is the only place the choice
/// lands. Default (unset) = the zero-run mask is ON.
static KEEP_ZERO_RUNS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Is the writer's zero-run mask off on this run? `--keep-zero-runs` (config `keep_zero_runs`, and
/// `--lossless`, which implies it) or `$MZPC_KEEP_ZERO_RUNS=1`. With it every profile point the
/// reader hands over is stored, the all-zero stretches included, and `zero-run-mask` is never
/// declared.
fn keep_zero_runs() -> bool {
    *KEEP_ZERO_RUNS.get().unwrap_or(&false) || env_flag("MZPC_KEEP_ZERO_RUNS") == Some(true)
}

/// `--lossless`, published like [`NO_MZ_LATTICE`]. [`Settings::resolve`] has already turned it into
/// the point layout with zero runs kept and no m/z grid; what remains for the lanes is the check
/// that the archive came out bit-exact ([`finish_archive`], [`fidelity::check_lossless`]).
static LOSSLESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn lossless() -> bool {
    *LOSSLESS.get().unwrap_or(&false)
}

/// `--force`, published like [`LOSSLESS`]: beyond overwriting an existing output it lets a
/// conversion go on where the lane would otherwise refuse the input as possibly the wrong data (an
/// imzML whose `.ibd` begins with another UUID, owner decision D7).
static FORCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn force() -> bool {
    *FORCE.get().unwrap_or(&false)
}

/// `--keep-contact` (config `keep_contact`), published like [`LOSSLESS`]: carry an mzML or imzML
/// header's `<contact>` into the archive and the exports ([`mzml_contact`]). Default off: dropped.
static KEEP_CONTACT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn keep_contact() -> bool {
    *KEEP_CONTACT.get().unwrap_or(&false)
}

/// CLI spelling of the signal representation to read. Mirrors `shimadzu::Representation`, and is
/// also what the Bruker BAF lane consumes directly (that module builds on Linux too, where the
/// `cfg(windows)` shimadzu enum does not exist).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepresentationArg {
    /// Read every representation the file contains (faithful default).
    Both,
    /// Read only profile data.
    Profile,
    /// Read only centroided data.
    Centroid,
}

/// Exit codes (shared contract, mirrors mzML2mzPeak).
mod exit {
    pub const OK: i32 = 0;
    pub const GENERIC: i32 = 1;
    pub const UNSUPPORTED: i32 = 3;
}

/// Marker error for "this input/format isn't supported in this build" — main maps it to exit 3
/// (distinct from a generic failure) so corpus runners can classify it as a skip, not a crash.
#[derive(Debug)]
#[allow(dead_code)] // only constructed when a vendor feature is OFF; downcast in main always refers to it
struct UnsupportedVendor(String);
impl std::fmt::Display for UnsupportedVendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UnsupportedVendor {}

/// mzPeak converter — a single command. Give an input and (optionally) an output:
///   * with `-o/--output`  → convert and write the `.mzpeak` archive
///   * without `--output`  → write nothing; just inspect the input and print a report
/// `-v` prints the inspection report even during a real conversion.
#[derive(Parser, Debug)]
#[command(
    name = "mzpeak-convert",
    version,
    about = "Convert MS data (mzML/imzML, Bruker, Thermo, SciEX, ...) to mzPeak — or to mzML with --to mzml",
    propagate_version = true
)]
struct Cli {
    /// Input file or vendor directory (mzML/.mzML.gz/imzML, Bruker .d, Thermo .raw).
    input: PathBuf,

    /// Output path. `.mzpeak` or `.mzML` (`.mzML.gz`) — the format is inferred from the extension;
    /// any other name is refused unless `--to` states the format. If omitted, NOTHING is written —
    /// the input is only inspected and a report (format, spectra, chromatograms) is printed.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Config file (YAML) setting defaults for any option below; explicit command-line flags win.
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Signal layout [default: chunked].
    #[arg(long, value_enum)]
    layout: Option<Layout>,

    /// Output format [default: inferred from the -o extension — `.mzML`→mzml, `.mzpeak`→mzpeak;
    /// required for any other output name]. `mzml`
    /// writes a plain mzML (vendor→mzML) instead of mzPeak, bypassing the mzPeak-specific encoders.
    #[arg(long, value_enum)]
    to: Option<OutputFormat>,

    /// Delta m/z chunking whatever a sample of the run says. By default the converter samples the
    /// run: delta when every sampled m/z is a 32-bit value (exact and smaller there), else the
    /// smaller of delta and the lossy numpress-linear on the sample (exact on a tie; the
    /// `encoding_prescan` index block states the choice). Delta stores each m/z as its difference
    /// from the one before, which gives the value back exactly when m/z are 32-bit values (most
    /// imzML) and wherever a 64-bit m/z is at most twice its predecessor. A 64-bit m/z more than
    /// twice its predecessor in the same chunk, which happens at any mass in sparse centroid
    /// spectra, can come back one unit in the last place off (1e-15 Da near m/z 10, 5e-13 Da near
    /// m/z 4000), as can the values after it in that chunk; and profile zero runs are still
    /// masked. For an archive that is bit-exact, use `--lossless`.
    #[arg(long)]
    no_numpress: bool,

    /// Keep zero-intensity runs: store every profile point the input holds. By default the writer
    /// keeps the zeros that flank signal and drops the rest of each all-zero stretch (declared as
    /// `zero-run-mask`), which leaves each spectrum a different subset of the m/z axis. With this
    /// flag no profile point is dropped and `zero-run-mask` is not declared; continuous-mode
    /// imaging data, whose pixels share one m/z axis, decodes to one shared axis only this way.
    /// `MZPC_KEEP_ZERO_RUNS=1` does the same from the environment. Refused on `--agilent-grid`,
    /// whose reader leaves the zero samples out itself. A continuous-mode imzML (`IMS:1000030`)
    /// keeps its zero runs without this flag, so its pixels decode to the one m/z axis the file
    /// stores; the flag remains the override for processed-mode input.
    #[arg(long)]
    keep_zero_runs: bool,

    /// Carry the `<contact>` of an mzML or imzML header (contact name, affiliation, address, URL,
    /// e-mail: `MS:1000586`–`MS:1000590`) into the archive's `file_description.contacts` and into
    /// the mzML export. By default it is dropped, with a note when the header states one: an
    /// archive is copied and published, and a name, an e-mail and a street address would travel
    /// with every copy. The export of an archive writes whatever its index holds, flag or not.
    #[arg(long)]
    keep_contact: bool,

    /// A bit-exact archive, or no archive: every point of the input stored in the input's order,
    /// each m/z and intensity with exactly the value the input holds. Selects the point layout
    /// with zero runs kept and no numpress, m/z lattice or TOF grid, and after writing checks the
    /// result (no signal transformation declared, every point stored, no column narrower than the
    /// input declares); when the check fails the conversion fails and nothing is written. mzML and
    /// imzML inputs only: on every other lane it is refused. Conflicts with `--layout chunked`,
    /// `--tof-grid auto|on`, `--agilent-grid` and an mzML output, and is refused while
    /// `MZPC_MAX_SPECTRA` caps the run. Larger than the default where m/z are 64-bit (2.4× on a
    /// 68-million-point profile imaging run), smaller where they are 32-bit values.
    #[arg(long)]
    lossless: bool,

    /// Disable the fixed-point m/z LATTICE for centroid peaks and store f64 `mz` instead.
    ///
    /// Some vendors hand over m/z that are really integers over a power of ten (Shimadzu `MassHigh`
    /// at 1e-9 Da, and the LabSolutions mzML export of the same acquisition). When the sampled
    /// centroids all land on such a lattice, the peaks facet is stored on the reference
    /// implementation's fitted linear grid (chunk-grid layout, one `MS:1003824` model per spectrum,
    /// every value within 1e-6 Da — 2e-7 Da in practice; declared as `grid-fit:1e-6Da` in
    /// `transformations`), which is markedly smaller than delta chunking on such data (−45 % on the
    /// m/z bytes of a 4.5 GB LabSolutions DIA mzML). Through 0.13 this was an exact Int64 point
    /// lattice of the converter's own; that layout is gone (readers still decode it).
    ///
    /// This flag turns the whole thing off, on every lane (the native Shimadzu `.lcd` one
    /// included); `MZPC_NO_MZ_LATTICE=1` does the same from the environment. Use it when the
    /// centroid m/z must survive to the last bit rather than to 1e-6 Da. Data that is not on a
    /// lattice is unaffected either way.
    #[arg(long)]
    no_mz_lattice: bool,

    /// m/z chunk width (Th) for the chunked layout [default: 50].
    #[arg(long)]
    chunk_size: Option<f64>,

    /// Zstd compression level (1–22) [default: 3; the timsTOF ims-compact lanes: 5, the measured
    /// byte-plane plateau]. An explicit value applies to every lane.
    #[arg(long)]
    zstd_level: Option<i32>,

    /// Overwrite the output if it already exists; also converts an imzML whose .ibd begins with
    /// another UUID than the header states (refused otherwise: the two files may not be a pair);
    /// with `--pixel-size`, also writes the supplied size over one the source states.
    #[arg(short, long)]
    force: bool,

    /// Imaging runs only: the pixel size in micrometres, `X` for square pixels or `X,Y`, written
    /// into the grid (`IMS:1000046/47`, with the max dimension from the pixel counts) when the
    /// source settles none — an imzML or mzML whose header states no size or one the pixel-size
    /// rule drops, a Bruker MALDI `.d` without a FlexImaging `.mis` raster step or a beam scan
    /// size, a Waters single row's missing axis, or an existing `.mzpeak` archive (the rewrite lane:
    /// the archive gains the size). A size the source does state is kept when it agrees and is an
    /// ERROR naming both values when it differs; with `--force` the supplied size is written over
    /// it. Declared `imaging:pixel-size-user-supplied`, recorded in `imaging_pixel_size` and as
    /// `metadata.imaging.pixel_size_source: user_supplied`. Refused on an mzML output and on a run
    /// that is not imaging. Config key `pixel_size`.
    #[arg(long, value_name = "X[,Y]")]
    pixel_size: Option<String>,

    /// Bruker timsTOF (TDF) only: disable the default lossless ims-compact integer-TOF storage and
    /// write standard f64 m/z instead.
    #[arg(long)]
    no_ims_compact: bool,


    /// Which signal representation to read when a vendor supplies BOTH profile and centroid for the
    /// same spectrum (Shimadzu `.lcd` does, and a Thermo `.raw` for its FT and Astral profile scans:
    /// the instrument's centroid list). `both` (the DEFAULT) is faithful to the raw data: profile
    /// goes to the `spectra_data` facet, centroid to `spectra_peaks`, and the metadata row carries
    /// both `number_of_data_points` and `number_of_peaks` so a reader knows which to read. `profile`
    /// / `centroid` force one view. A requested representation the file does not contain is a
    /// warning, not an error — the other one is written instead of producing an empty archive.
    /// Honoured by the Thermo `.raw`, Shimadzu `.lcd` and Bruker BAF readers (Thermo and BAF: mzPeak
    /// output only). The vendor's centroids are declared as `vendor-centroids` (beside the profile)
    /// or `vendor-centroids:profile-dropped` in `transformations`, and as MS:1000035 `peak picking`
    /// in the conversion's processing method [default: both].
    #[arg(long, value_enum)]
    representation: Option<RepresentationArg>,

    /// The MS levels `--representation` applies to (repeatable or comma-list, as `--ms-level`);
    /// every other level keeps the default `both`. `--representation centroid --representation-levels 1`
    /// writes MS1 as the vendor's centroids only and leaves MS2 as the file has it. Honoured
    /// wherever `--representation` is, on a per-spectrum basis (Thermo `.raw`, Shimadzu `.lcd`);
    /// the Bruker BAF reader chooses for the whole run and ignores it, with a warning.
    #[arg(long, value_name = "LEVELS", value_delimiter = ',')]
    representation_levels: Vec<u8>,

    /// Row cap of a signal facet's row group (`$MZPC_ROW_GROUP_ROWS`). A row is a point in the
    /// point layout and a chunk in the chunked one. Smaller groups give a parallel or random-access
    /// reader more, smaller units, at a size cost: each group restarts its column pages and
    /// statistics. A row group always holds whole spectra, so a spectrum larger than the cap gets a
    /// group of its own. [default: 1,048,576; 8,192 on the timsTOF ims-compact lane]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    row_group_rows: Option<u64>,

    /// Byte cap of a signal facet's row group, in MiB of uncompressed Arrow buffers
    /// (`$MZPC_ROW_GROUP_MB`; fractions allowed). The group closes at the first spectrum boundary
    /// that would exceed it or `--row-group-rows`, whichever comes first. [default: 48]
    #[arg(long, value_name = "MIB")]
    row_group_mb: Option<f64>,

    /// Bruker timsTOF (TDF) ims-compact only — 50-Th chunks, **ON BY DEFAULT**. Each frame's peaks
    /// are split into true m/z bins (override the width with `--chunk-size`, in Th) on the reference
    /// implementation's chunk grid: every chunk row keeps its real m/z bounds (page-prunable, so m/z
    /// window queries read only the chunks they need) and its points as integer TOF bins and TIMS
    /// scan numbers under the frame's own vendor calibration models (`mz_grid`,
    /// `mean_inverse_reduced_ion_mobility_grid`; exact, SDK-verified). Accepting the flag explicitly
    /// is inert and says so.
    #[arg(long)]
    ims_chunked: bool,

    /// Bruker timsTOF (TDF) ims-compact only: one chunk per frame instead of 50-Th chunks — the same
    /// grid rows, whole-frame access in one row, no m/z pruning within a frame. (Through 0.13 this
    /// selected a flat point table of absolute TOF bins; that layout is gone.)
    #[arg(long)]
    no_ims_chunked: bool,

    /// Read Bruker TDF/TSF `.d` via the official Bruker timsdata SDK (parallel path to the default
    /// pure-Rust readers; Windows/Linux only, needs timsdata.dll/libtimsdata.so). On a TDF `.d` this
    /// still writes the lossless integer-TOF ims-compact layout — the SDK exposes the raw TOF index
    /// too. Add `--no-ims-compact` for f64 m/z.
    #[arg(long)]
    bruker_sdk: bool,

    /// Bruker timsTOF (TDF): disable this converter's vendor-grade scan→1/K0 recalibration (the
    /// `TimsCalibration` ModelType-2 model) and use timsrust's linear approximation.
    /// Recalibration is ON by default. The ims-compact path applies the choice to arrays and
    /// params alike. `--no-ims-compact` takes its mobility ARRAYS from mzdata's TDF reader, which
    /// (since mzdata 0.66) applies the same ModelType-2 calibration itself, unconditionally, so
    /// there the flag switches only the precursor/scan/window-limit params. INERT with `--to mzml`:
    /// that export keeps every 1/K0 on the model its mobility arrays use, so each window's limits
    /// bracket its own peaks.
    #[arg(long)]
    no_tims_recalibration: bool,

    /// Do not embed vendor side-files into the archive.
    #[arg(long)]
    no_vendor: bool,

    /// Do not synthesize TIC + base-peak chromatograms from the MS1 spectra. By default a TIC and a base-peak
    /// chromatogram are summed over the MS1 spectra, each only when the source carries no chromatogram of that
    /// kind; every chromatogram the source carries is stored in any case
    #[arg(long)]
    no_chromatograms: bool,

    /// Vendor side-file rule (repeatable): `glob=embed` or `glob=drop`, the glob matched in any letter
    /// case against a file's name or its `/`-separated path inside the vendor directory. Highest
    /// precedence.
    #[arg(long)]
    aux: Vec<String>,

    /// **Standard-lane inputs (mzML/imzML, Thermo `.raw`, TDF with `--no-ims-compact`, `--via-msconvert`),
    /// imaging runs only:** embed an optical image VERBATIM into the archive as
    /// `images/image_NNNN.<ext>` with a `metadata.imaging` overlay affine. Repeatable. A bad/missing
    /// path, or a run with no pixel positions, ERRORS the conversion (strict). An
    /// `<input-stem>-opticalimage.{tif,tiff,png,jpg}` sibling is additionally auto-discovered
    /// (best-effort: warn + skip if unreadable or the run is not imaging).
    #[arg(long)]
    image: Vec<PathBuf>,

    /// **Standard-lane inputs (as for `--image`); refused on the native vendor and ims-compact lanes:**
    /// embed an SDRF (sample-metadata) TSV VERBATIM as
    /// `sample_metadata/sdrf.tsv` with `metadata.study` + `metadata.sample_metadata` back-refs. A
    /// missing/unreadable path ERRORS the conversion.
    #[arg(long)]
    sdrf: Option<PathBuf>,

    /// mzPeak input only: keep spectra whose time is within MIN-MAX (unit matches stored spectrum.time).
    #[arg(long, value_name = "MIN-MAX")]
    rt: Option<String>,

    /// mzPeak input only: keep spectra with these MS levels (repeatable or comma-list).
    #[arg(long = "ms-level", value_delimiter = ',')]
    ms_level: Vec<u8>,

    /// mzPeak input only: drop archive members matching this glob (repeatable).
    #[arg(long = "drop-aux")]
    drop_aux: Vec<String>,

    /// **Inputs read through mzdata only** (mzML incl. `--via-msconvert`, imzML, Thermo `.raw`, and a
    /// TDF read as f64 m/z under `--no-ims-compact` or the ims-compact fallback): compactify
    /// exact-lattice TOF profile data by DETECTING an integer flight-time grid in the decoded f64 m/z
    /// and storing each spectrum as a chunk-grid row (`MS:1003825` model `[c0, c1, 1]`, integer
    /// indices) instead, recovering `m/z = (c0 + c1·k)²`. **Off by default** and
    /// bounded-lossy (reconstruction within `MZPC_TOF_GRID_PPM`, default 5 ppm) — it reverse-engineers the grid msconvert
    /// discarded. `auto` applies it when a strict fit passes; `on` requires the fit (errors otherwise);
    /// `off` keeps exact f64. An imaging run skips it, with a warning. The native vendor lanes other
    /// than SCIEX ignore it: the timsTOF ims-compact lanes, `--agilent-grid` and the Shimadzu
    /// profile facet store the vendor's own integer grid (exact models), and the Bruker TSF/BAF,
    /// Agilent MHDAC (with a warning) and Waters lanes store the m/z their reader returns.
    ///
    /// **Native SCIEX `.wiff` (Windows):** Clearcore2 hands over decoded f64 m/z only, so that
    /// lane also fits the grid statistically. There the default (flag absent) is `auto` — the
    /// per-spectrum fit within the same bound, unchanged from earlier releases — `off` stores the
    /// exact f64 m/z the vendor library returned (the opt-out the fidelity invariant requires), and
    /// `on` errors when no run-wide digitizer clock can be fitted.
    #[arg(long, value_enum)]
    tof_grid: Option<TofGridMode>,

    /// SciEX `.wiff` holding SEVERAL samples: which one to convert (1-based). An archive is ONE
    /// run, so a multi-sample file is refused without this (concatenating the samples under one
    /// run id was a conversion of none of them). Inert, with a warning, on any other input. The
    /// msconvert lanes map it to
    /// `--runIndexSet <N-1>` and refuse a multi-run file without it: msconvert writes every run
    /// onto the one output, so only the LAST would survive.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    sample: Option<u32>,

    /// Agilent Q-TOF **profile** `.d` only: read the integer flight-time grid straight from
    /// `AcqData/MSProfile.bin` (pure Rust, no MHDAC/msconvert) and store the vendor's bin ordinals
    /// as chunk-grid rows, each scan under its own `MS:1003825` model (the MassHunter calibration
    /// drifts from scan to scan), in `spectra_data` (it is profile data). The grid is the bare
    /// quadratic; MassHunter's polynomial refinement (up to ~7.5 ppm) rides verbatim in the
    /// `agilent_calibration` index block.
    /// Far smaller than the msconvert lane (≈0.14×). OFF by default; only applies when
    /// `AcqData/MSProfile.bin` is non-empty (centroid-only `.d` fall through to the standard path).
    #[arg(long)]
    agilent_grid: bool,

    /// Read the input via ProteoWizard `msconvert` (→ mzML → mzPeak). Cross-vendor path for formats
    /// without a native reader in this build (Agilent `.d`, SciEX `.wiff`, ...).
    #[arg(long)]
    via_msconvert: bool,

    /// Path to the `msconvert` executable (else `$MSCONVERT_PATH`, else `msconvert` on PATH).
    #[arg(long)]
    msconvert_path: Option<PathBuf>,

    /// Verbose: print the inspection report and debug logs (repeat `-vv` for trace logs). An
    /// explicit `-v` / `-q` WINS over `RUST_LOG`; `RUST_LOG` is consulted only when neither flag is
    /// given (default level `info`).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Silence all logs except errors (wins over `RUST_LOG`, see `-v`).
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,
}

#[derive(ValueEnum, serde::Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Layout {
    /// Chunked m/z layout (default; numpress-linear or delta).
    Chunked,
    /// Flat point layout (one row per m/z–intensity pair).
    Point,
}

/// Output container. `mzpeak` is the default. `mzml` bypasses the mzPeak encoders entirely and
/// writes a plain mzML through the mzdata writer — turning the tool into a cross-platform
/// vendor→mzML converter for every format it can read natively (mzML/imzML, Thermo `.raw`, Bruker
/// TDF/TSF/BAF, plus the Windows native vendor readers: SciEX/Waters/Agilent/Shimadzu).
#[derive(ValueEnum, serde::Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum OutputFormat {
    Mzpeak,
    Mzml,
}

/// Infer the output format from the `-o` file extension, any case: `.mzML` (or `.mzML.gz`) → mzML,
/// `.mzpeak` → mzPeak. Any other name is refused: only `--to` can say what to write under it.
///
/// Through 0.16.0 "everything else" was mzPeak, so `-o run.imzML` (or `.mzXML`, `.mgf`, a typo, no
/// extension at all) exited 0 having written a ZIP archive under that name — nothing reads it as
/// what its name says, and nothing told the user. This is the ONE place a format is derived from a
/// name: the lanes take `Settings::output_format`, and their own temporaries (`x.mzpeak.tmp`,
/// `x.mzML.tmp.gz`, the pre-scan trials) are built from an output already accepted here.
fn infer_output_format(output: &Path) -> Result<OutputFormat> {
    // `x.mzML.gz` is an mzML request too: look through a trailing `.gz` before deciding. Without
    // this the last extension is `gz`, and the request is no format at all. `x.mzpeak.gz` is not a
    // name for either: an archive is a ZIP, and nothing here gzips one.
    let gz = has_gz_suffix(output);
    let inner = if gz { output.with_extension("") } else { output.to_path_buf() };
    let ext = inner.extension().and_then(|e| e.to_str());
    match ext {
        Some(e) if e.eq_ignore_ascii_case("mzml") => return Ok(OutputFormat::Mzml),
        Some(e) if e.eq_ignore_ascii_case("mzpeak") && !gz => return Ok(OutputFormat::Mzpeak),
        _ => {}
    }
    let named = match output.extension().and_then(|e| e.to_str()) {
        Some(_) if gz && ext.is_some_and(|e| e.eq_ignore_ascii_case("mzpeak")) => "`.mzpeak.gz` names".to_string(),
        Some(e) => format!("its extension `.{e}` names"),
        None => "a name without an extension states".to_string(),
    };
    let hint = match ext {
        Some(e) if !gz && (e.eq_ignore_ascii_case("imzml") || e.eq_ignore_ascii_case("ibd")) => " (imzML is read, not written)",
        _ => "",
    };
    bail!(
        "-o {}: the output format is taken from the extension, and {named} neither format this tool \
         writes{hint}: `.mzpeak` (an mzPeak archive) or `.mzML` (mzML; `.mzML.gz` gzip-compressed). \
         Name the output accordingly, or state the format with --to mzpeak|mzml to write it under \
         this name",
        output.display()
    )
}

/// Does the path end in `.gz` (any case)?
fn has_gz_suffix(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("gz"))
}

/// **The one mzML epilogue**, for all four export lanes ([`convert_to_mzml`],
/// [`filter_mzpeak_to_mzml`], [`write_native_mzml`], `write_agilent_profile_mzml`): close the writer,
/// drop the sink, rename the temporary onto `output`.
///
/// Taking `w` BY VALUE is the point. A `.mzML.gz` sink writes its gzip trailer only when the encoder
/// drops, so the sink must be closed before the rename or the renamed file is a truncated gzip. That
/// order used to be carried by a comment beside a hand-written `drop(w)` in four places; here it is
/// structural — the writer cannot outlive the call, and no caller can forget the drop.
///
/// A lane that wrote no chromatogram of its own (`write_agilent_profile_mzml`, and
/// `write_native_mzml` for a source that is not a directory) gets the writer's TIC and base-peak pair
/// here through [`write_source_chromatograms_mzml`], in time order, where the writer's close would
/// have written them in spectrum order; every lane's summaries are sorted the same way.
fn finish_mzml(mut w: mzdata::io::mzml::MzMLWriter<Box<dyn Write>>, tmp_guard: TmpGuard, output: &Path) -> Result<()> {
    use mzdata::prelude::SpectrumWriter;
    if !w.wrote_summaries {
        write_source_chromatograms_mzml(&mut w, std::iter::empty())?;
    }
    SpectrumWriter::close(&mut w)
        .map_err(|e| anyhow!("finalizing mzML {}: {e}", output.display()))?;
    drop(w);
    tmp_guard.finish(output)?;
    log::info!("wrote {}", output.display());
    Ok(())
}

/// The byte sink for an mzML export: the plain file, or a streaming gzip encoder when the requested
/// name ends in `.gz`. The XML is compressed AS it is written — one pass, no re-read. Both the mzML
/// writer and the encoder finish on drop (the writer closes the document, the encoder writes the
/// gzip trailer), which is why the four export sites can let `w` fall out of scope as before. Above
/// both sit five sinks that change what mzdata's writer states wrongly:
/// [`mzml_isolation::TargetOnlyWindows`] leaves an isolation window of unknown width target-only (the
/// writer prints offsets of ±target), [`mzml_unstated::UnstatedTerms`] removes what the lanes marked
/// as stated by nobody (a polarity, a start time, an injection time, a selected-ion intensity or a
/// collision energy of 0) and the lists the schema does not have (a precursor list without a
/// member or in a chromatogram, a chromatogram list without a chromatogram),
/// [`mzml_wavelength::WavelengthSpectra`] removes the terms the writer invents for a wavelength
/// spectrum, all three in place, and [`mzml_header::HeaderFixes`] writes the header's
/// `<scanSettingsList>` as the schema has it, declares `cv` — a vocabulary the document uses beside
/// MS and UO, the only two the writer lists — leaves out the empty elements the schema does not
/// take and states the run as `run` holds it once the lane has filled it
/// ([`prepare_mzml_header`]), moving the index's offsets by what all that adds or takes. Last, on
/// the bytes as they are stored — after every rewrite above it — [`mzml_index::IndexFixes`] points
/// each offset of the index at its element, leaves out an index without an offset and writes the
/// checksum of what the file holds.
/// `contacts` are the `<contact>` elements the header gets ([`mzml_contact::Contact::xml`]; none
/// unless `--keep-contact` found some, or an archive's index holds them).
fn mzml_sink(output: &Path, cv: impl IntoIterator<Item = mzml_header::Cv>, run: &mzml_header::RunCell, contacts: Vec<String>) -> Result<Box<dyn Write>> {
    let file = fs::File::create(output).with_context(|| format!("creating {}", output.display()))?;
    let sink: Box<dyn Write> = if has_gz_suffix(output) {
        log::info!("output name ends in .gz: gzip-compressing the mzML as it is written");
        Box::new(flate2::write::GzEncoder::new(file, flate2::Compression::default()))
    } else {
        Box::new(file)
    };
    let sink = mzml_header::HeaderFixes::with_run(mzml_index::IndexFixes::new(sink), cv, run.clone(), contacts);
    let sink = mzml_unstated::UnstatedTerms::new(mzml_wavelength::WavelengthSpectra::new(sink));
    Ok(Box::new(mzml_isolation::TargetOnlyWindows::new(sink)))
}

/// The `<contact>` elements of an mzML or imzML header ([`mzml_contact`]) for the lanes that can
/// carry them: read and handed over under `--keep-contact`; otherwise none, with one note when the
/// header states some (the default drops them, owner decision D11). `scan_lane`: the input is an
/// mzML or imzML — nothing else has a header to read.
fn header_contacts(input: &Path, read_path: &Path, scan_lane: bool) -> Vec<mzml_contact::Contact> {
    if !scan_lane {
        if keep_contact() {
            log::info!("--keep-contact: {} is not an mzML or imzML, and no other input states a contact", input.display());
        }
        return Vec::new();
    }
    let contacts = match mzml_contact::read(read_path) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("{}: the header's <contact> was not read ({e:#}); none carried", input.display());
            return Vec::new();
        }
    };
    if contacts.is_empty() {
        return contacts;
    }
    let names: Vec<String> = contacts.iter().map(mzml_contact::Contact::summary).collect();
    if keep_contact() {
        log::info!("--keep-contact: {} contact(s) of the header carried ({})", contacts.len(), names.join(", "));
        contacts
    } else {
        log::info!(
            "the header's <contact> ({}) is not carried: a name, an e-mail or an address would travel with every copy of the \
             output; --keep-contact carries it",
            names.join(", ")
        );
        Vec::new()
    }
}

/// The refusal of an imzML whose `.ibd` begins with another UUID than its header states
/// (`IMS:1000080`): the two files are not the pair the imzML describes, and the signal could be
/// another run's — the one case the imaging checks refuse rather than declare (owner decision D7).
/// `--force` converts anyway, warned and recorded. An `.ibd` shorter than a UUID (empty, truncated)
/// begins with none: the message says so, with the file's length ([`imaging::found_uuid_text`]).
fn ibd_uuid_mismatch_error(ibd: &Path, stated: &str, found: &str) -> anyhow::Error {
    anyhow!(
        "{}: the .ibd begins with {}, the imzML states {stated}: they are not the pair the imzML describes, and \
         the signal could be another run's. Not converted. Pass --force to convert anyway: the mismatch is then warned \
         about, the stated UUID kept, and (in an archive) declared as {} with the UUID found in metadata.imaging.provenance",
        ibd.display(),
        imaging::found_uuid_text(found),
        imaging::IBD_UUID_MISMATCH
    )
}

/// The index key of the writer's `file_description` block, which [`finish_archive`] completes with
/// a lane's additions under the same key ([`contacts_block`]).
const FILE_DESCRIPTION_BLOCK: &str = mzpeak_prototyping::constants::FILE_DESCRIPTION_KEY;

/// The lane's addition to `file_description`: the header's contacts, as the spec's `contacts`
/// array ([`mzml_contact::Contact::index_json`]); nothing when there are none.
fn contacts_block(contacts: &[mzml_contact::Contact]) -> Option<(String, serde_json::Value)> {
    (!contacts.is_empty())
        .then(|| (FILE_DESCRIPTION_BLOCK.to_string(), serde_json::json!({"contacts": contacts.iter().map(mzml_contact::Contact::index_json).collect::<Vec<_>>()})))
}

/// The signal a spectrum hands the writer, for the imaging marker: its m/z array against the run's
/// one axis (`shared`, a continuous-mode imzML) and, of a positioned spectrum written at `ms_level`
/// 1, the range the writer stores (`range`, `None` for any other spectrum: `mz_range` is over the
/// positioned MS1 spectra; `masked`: the zero-run mask is on, which applies to a profile spectrum).
/// The writer takes a centroid spectrum's peak set, which mzdata built from the same arrays, so the
/// arrays are the values either way; a spectrum without arrays gives the peak set's m/z, and without
/// either an empty one.
fn observe_stored_signal(entry: &MultiLayerSpectrum, shared: Option<&mut imaging::SharedAxis>, range: Option<&mut imaging::StoredRange>, masked: bool) {
    let profile = entry.signal_continuity() == mzdata::spectrum::SignalContinuity::Profile;
    if let Some(arrays) = entry.arrays.as_ref() {
        let mzs = arrays.mzs().ok();
        let mzs: &[f64] = mzs.as_deref().unwrap_or(&[]);
        if let Some(s) = shared {
            s.observe(mzs);
        }
        if let Some(range) = range {
            let intensities = arrays.get(&ArrayType::IntensityArray).and_then(|a| a.to_f64().ok());
            range.observe(mzs, intensities.as_deref(), masked && profile);
        }
    } else {
        let mzs: Vec<f64> = entry.peaks.as_ref().map(|p| p.iter().map(|peak| peak.mz).collect()).unwrap_or_default();
        if let Some(s) = shared {
            s.observe(&mzs);
        }
        if let Some(range) = range {
            range.observe(&mzs, None, false);
        }
    }
}

/// When to apply the statistically-DETECTED TOF-grid m/z encoding (strategy A). This
/// reverse-engineers an integer flight-time grid from already-decoded f64 m/z, so it is
/// bounded-lossy (reconstruction within `MZPC_TOF_GRID_PPM`, default 5 ppm). It applies on the mzML path (default `off`) and
/// on the native SCIEX lane, whose vendor library also returns only decoded f64 (default `auto`
/// there — see `Cli::tof_grid`); the lane reads the resolved `Option<TofGridMode>` so it can tell
/// "not given" from an explicit `off`. Native readers with the true grid (Bruker, `--agilent-grid`) do NOT
/// use this — they read it from the vendor calibration (strategy B), lossless by construction.
#[derive(ValueEnum, serde::Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
enum TofGridMode {
    /// Never apply the detected grid; keep exact f64 m/z. (default — exact is the safe choice)
    #[default]
    Off,
    /// Apply only when a strict grid fit passes (within `MZPC_TOF_GRID_PPM`); otherwise keep f64 m/z.
    Auto,
    /// Require the grid fit; error if the input is not griddable.
    On,
}

/// Config-file schema: every overridable option, all optional. Loaded from `--config`. Precedence:
/// explicit command-line flag > config-file value > built-in default.
#[derive(serde::Deserialize, Default, Debug)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    output: Option<PathBuf>,
    to: Option<OutputFormat>,
    layout: Option<Layout>,
    no_numpress: Option<bool>,
    keep_zero_runs: Option<bool>,
    keep_contact: Option<bool>,
    lossless: Option<bool>,
    no_mz_lattice: Option<bool>,
    chunk_size: Option<f64>,
    zstd_level: Option<i32>,
    force: Option<bool>,
    no_ims_compact: Option<bool>,
    ims_chunked: Option<bool>,
    no_ims_chunked: Option<bool>,
    bruker_sdk: Option<bool>,
    no_tims_recalibration: Option<bool>,
    no_vendor: Option<bool>,
    no_chromatograms: Option<bool>,
    aux: Option<Vec<String>>,
    image: Option<Vec<PathBuf>>,
    sdrf: Option<PathBuf>,
    tof_grid: Option<TofGridMode>,
    agilent_grid: Option<bool>,
    via_msconvert: Option<bool>,
    msconvert_path: Option<PathBuf>,
    // The six below were missing until 0.9.13 although `--config` promised "any option": a file
    // with `representation: profile` was rejected as an unknown field.
    representation: Option<RepresentationArg>,
    representation_levels: Option<Vec<u8>>,
    rt: Option<String>,
    ms_level: Option<Vec<u8>>,
    drop_aux: Option<Vec<String>>,
    verbose: Option<u8>,
    quiet: Option<bool>,
    // Missing from 0.11.3, when `--sample` arrived, until this key: rejected as an unknown field.
    sample: Option<u32>,
    pixel_size: Option<PixelSizeConfig>,
}

/// `pixel_size:` in the config file: `10`, `"10,20"` or `[10, 20]`, in micrometres — parsed as the
/// command line's `X[,Y]` is.
#[derive(serde::Deserialize, Debug, Clone)]
#[serde(untagged)]
enum PixelSizeConfig {
    Number(f64),
    Text(String),
    Pair([f64; 2]),
}

impl PixelSizeConfig {
    fn text(&self) -> String {
        match self {
            PixelSizeConfig::Number(n) => n.to_string(),
            PixelSizeConfig::Text(t) => t.clone(),
            PixelSizeConfig::Pair([x, y]) => format!("{x},{y}"),
        }
    }
}

/// Effective settings after merging CLI over config-file over defaults.
struct Settings {
    output: Option<PathBuf>,
    output_format: OutputFormat,
    layout: Layout,
    no_numpress: bool,
    /// `--keep-zero-runs` (or `--lossless`): the writer's zero-run mask off.
    keep_zero_runs: bool,
    /// `--keep-contact`: an mzML/imzML header's `<contact>` carried ([`KEEP_CONTACT`]).
    keep_contact: bool,
    /// `--lossless`: a bit-exact archive or a failed conversion. Already folded into `layout`,
    /// `no_numpress`, `keep_zero_runs`, `no_mz_lattice` and `tof_grid` by `resolve`.
    lossless: bool,
    /// `--no-mz-lattice`: store f64 `mz` even when the centroids are on a fixed-point lattice.
    no_mz_lattice: bool,
    chunk_size: f64,
    zstd_level: i32,
    /// zstd level for the byte-plane timsTOF ims-compact path. Defaults to 5 (the measured plateau —
    /// higher levels add time, not compression) rather than the general default of 3; an explicit
    /// `--zstd-level` still wins.
    ims_zstd_level: i32,
    force: bool,
    no_ims_compact: bool,
    /// timsTOF ims-compact: 50-Th (`--chunk-size`) grid chunks (default) or one chunk per frame.
    ims_chunked: bool,
    bruker_sdk: bool,
    tims_recalibration: bool,
    no_vendor: bool,
    chromatograms: bool,
    aux: Vec<String>,
    image: Vec<PathBuf>,
    sdrf: Option<PathBuf>,
    /// `None` = not given anywhere. Lanes decide their own default: the mzML path maps it to
    /// `Off`, the native SCIEX lane to `Auto` (see `Cli::tof_grid`).
    tof_grid: Option<TofGridMode>,
    agilent_grid: bool,
    via_msconvert: bool,
    msconvert_path: Option<PathBuf>,
    representation: RepresentationArg,
    /// `--representation-levels`: empty = every level.
    representation_levels: Vec<u8>,
    rt: Option<String>,
    ms_level: Vec<u8>,
    drop_aux: Vec<String>,
    verbose: u8,
    quiet: bool,
    /// `--sample`: which sample of a multi-sample SciEX `.wiff` (1-based), published as `SCIEX_SAMPLE`.
    sample: Option<u32>,
    /// `--pixel-size X[,Y]` (config `pixel_size`), with `--force` folded in: an imaging grid the
    /// source leaves unsized gets this size (`imaging::apply_user_pixel_size`).
    pixel_size: Option<imaging::UserPixelSize>,
    /// The options the user supplied ON THE COMMAND LINE (a config-file value is a standing default
    /// and is never counted here — see `resolve`), by
    /// their command-line spelling. [`refuse_unsupported_flags`] checks these, and only these,
    /// against the lane: a built-in default is never something a lane can be accused of dropping.
    given: Vec<&'static str>,
}

impl Settings {
    fn resolve(cli: &Cli) -> Result<Self> {
        let fc: FileConfig = match &cli.config {
            Some(p) => {
                let text = fs::read_to_string(p)
                    .with_context(|| format!("reading config {}", p.display()))?;
                serde_yaml::from_str(&text)
                    .with_context(|| format!("parsing config {}", p.display()))?
            }
            None => FileConfig::default(),
        };
        // CLI bool flags are "enable" switches, so they OR with the config value (the CLI can only
        // turn a switch on, matching its own expressiveness); typed options take the CLI value when
        // given, else the config value, else the built-in default.
        let output = cli.output.clone().or(fc.output);
        // Output format: explicit --to wins, else config, else infer from the -o extension
        // (`.mzML`→mzml, `.mzpeak`→mzpeak, anything else refused). Without -o nothing is written.
        let output_format = match (cli.to.or(fc.to), output.as_deref()) {
            (Some(format), _) => format,
            (None, Some(output)) => infer_output_format(output)?,
            (None, None) => OutputFormat::Mzpeak,
        };
        // "Given" = set on the COMMAND LINE. A config file is a standing profile applied to every
        // invocation, so a value there is a default, not this run's intent — counting it would make
        // a profile that carries `zstd_level: 12` refuse the `.mzpeak` filter lane outright. Kept
        // beside the merge so a new option cannot be added to one list and forgotten in the other.
        let mut given: Vec<&'static str> = Vec::new();
        let mut note = |on: bool, flag: &'static str| {
            if on {
                given.push(flag);
            }
        };
        note(cli.layout.is_some(), "--layout");
        note(cli.no_numpress, "--no-numpress");
        note(cli.keep_zero_runs, "--keep-zero-runs");
        note(cli.keep_contact, "--keep-contact");
        note(cli.lossless, "--lossless");
        note(cli.no_mz_lattice, "--no-mz-lattice");
        note(cli.chunk_size.is_some(), "--chunk-size");
        note(cli.zstd_level.is_some(), "--zstd-level");
        note(cli.no_ims_compact, "--no-ims-compact");
        note(cli.representation.is_some(), "--representation");
        note(cli.ims_chunked, "--ims-chunked");
        note(cli.no_ims_chunked, "--no-ims-chunked");
        note(cli.bruker_sdk, "--bruker-sdk");
        note(cli.no_tims_recalibration, "--no-tims-recalibration");
        note(cli.no_vendor, "--no-vendor");
        note(cli.no_chromatograms, "--no-chromatograms");
        // `--aux` / `--image` follow the same rule: a profile's `aux:` / `image:` list is a default
        // (exactly as its `sdrf:` is), so it takes effect where a lane can use it and cannot make a
        // lane refuse.
        note(!cli.aux.is_empty(), "--aux");
        note(!cli.image.is_empty(), "--image");
        note(cli.sdrf.is_some(), "--sdrf");
        note(cli.tof_grid.is_some(), "--tof-grid");
        note(cli.sample.is_some(), "--sample");
        note(cli.agilent_grid, "--agilent-grid");
        // clap refuses `--sample 0`; a config file gets the same answer rather than sample 1.
        if fc.sample == Some(0) {
            bail!("sample: 0 in the config file; samples are numbered from 1");
        }
        note(cli.via_msconvert, "--via-msconvert");
        note(cli.msconvert_path.is_some(), "--msconvert-path");
        note(cli.pixel_size.is_some(), "--pixel-size");
        let force = cli.force || fc.force.unwrap_or(false);
        // Parsed here, so a malformed size is refused before any lane opens the input. Only the
        // command line's --force writes the supplied size over one the source states: a config
        // file's standing `force: true` overwrites outputs, and acknowledges no contradiction of
        // this run (owner principle P3).
        let pixel_size = match cli.pixel_size.clone().or_else(|| fc.pixel_size.as_ref().map(PixelSizeConfig::text)) {
            Some(text) => Some(imaging::UserPixelSize::parse(&text, cli.force)?),
            None => None,
        };
        // `--lossless` is an umbrella: it IS the point layout with zero runs kept and no m/z grid
        // of any kind. A setting that asks for the opposite, on the command line or in the config
        // file, is a contradiction to refuse, not a preference to override in silence.
        let lossless = cli.lossless || fc.lossless.unwrap_or(false);
        let layout = cli.layout.or(fc.layout);
        let tof_grid = cli.tof_grid.or(fc.tof_grid);
        let agilent_grid = cli.agilent_grid || fc.agilent_grid.unwrap_or(false);
        if lossless {
            let against: Vec<&str> = [
                (layout == Some(Layout::Chunked), "--layout chunked"),
                (matches!(tof_grid, Some(TofGridMode::Auto | TofGridMode::On)), "--tof-grid auto|on"),
                (agilent_grid, "--agilent-grid"),
                (output_format == OutputFormat::Mzml, "an mzML output (--to mzml or an .mzML name)"),
            ]
            .into_iter()
            .filter_map(|(on, what)| on.then_some(what))
            .collect();
            if !against.is_empty() {
                bail!(
                    "--lossless conflicts with {} (command line or config file): it writes a \
                     bit-exact mzPeak archive in the point layout, with zero runs kept and no m/z \
                     grid. Drop one or the other.",
                    against.join(", ")
                );
            }
        }
        Ok(Settings {
            output,
            output_format,
            layout: if lossless { Layout::Point } else { layout.unwrap_or(Layout::Chunked) },
            no_numpress: lossless || cli.no_numpress || fc.no_numpress.unwrap_or(false),
            keep_zero_runs: lossless || cli.keep_zero_runs || fc.keep_zero_runs.unwrap_or(false),
            keep_contact: cli.keep_contact || fc.keep_contact.unwrap_or(false),
            lossless,
            no_mz_lattice: lossless || cli.no_mz_lattice || fc.no_mz_lattice.unwrap_or(false),
            chunk_size: cli.chunk_size.or(fc.chunk_size).unwrap_or(50.0),
            zstd_level: cli.zstd_level.or(fc.zstd_level).unwrap_or(3),
            // 22, not 5: the chunked timsTOF layout is written once and read many times, and the
            // measured gain over level 5 (1.4% on 2485.d) is worth the encode time on a corpus that
            // is distributed. `--zstd-level` still overrides it for every lane.
            ims_zstd_level: cli.zstd_level.or(fc.zstd_level).unwrap_or(22),
            force,
            no_ims_compact: cli.no_ims_compact || fc.no_ims_compact.unwrap_or(false),
            // Chunked is the default since 0.12.1. `--no-ims-chunked` (or `no_ims_chunked: true`,
            // or the older `ims_chunked: false`) goes to one chunk per frame.
            ims_chunked: !(cli.no_ims_chunked || fc.no_ims_chunked.unwrap_or(false))
                && fc.ims_chunked.unwrap_or(true),
            bruker_sdk: cli.bruker_sdk || fc.bruker_sdk.unwrap_or(false),
            tims_recalibration: !(cli.no_tims_recalibration
                || fc.no_tims_recalibration.unwrap_or(false)),
            no_vendor: cli.no_vendor || fc.no_vendor.unwrap_or(false),
            chromatograms: !(cli.no_chromatograms || fc.no_chromatograms.unwrap_or(false)),
            aux: if cli.aux.is_empty() { fc.aux.unwrap_or_default() } else { cli.aux.clone() },
            image: if cli.image.is_empty() { fc.image.unwrap_or_default() } else { cli.image.clone() },
            sdrf: cli.sdrf.clone().or(fc.sdrf),
            tof_grid: if lossless { Some(TofGridMode::Off) } else { tof_grid },
            agilent_grid,
            via_msconvert: cli.via_msconvert || fc.via_msconvert.unwrap_or(false),
            msconvert_path: cli.msconvert_path.clone().or(fc.msconvert_path),
            representation: cli.representation.or(fc.representation).unwrap_or(RepresentationArg::Both),
            representation_levels: if cli.representation_levels.is_empty() {
                fc.representation_levels.unwrap_or_default()
            } else {
                cli.representation_levels.clone()
            },
            rt: cli.rt.clone().or(fc.rt),
            ms_level: if cli.ms_level.is_empty() { fc.ms_level.unwrap_or_default() } else { cli.ms_level.clone() },
            drop_aux: if cli.drop_aux.is_empty() { fc.drop_aux.unwrap_or_default() } else { cli.drop_aux.clone() },
            // `-v` is a count, so "given" is `> 0`; the config value fills in only when the command
            // line said nothing. `quiet` ORs like the other enable switches (clap already refuses
            // `-q -v` together; a config `quiet: true` under a command-line `-v` keeps quiet, which
            // is what `init_logging` has always done when both were set).
            verbose: if cli.verbose > 0 { cli.verbose } else { fc.verbose.unwrap_or(0) },
            quiet: cli.quiet || fc.quiet.unwrap_or(false),
            sample: cli.sample.or(fc.sample),
            pixel_size,
            given,
        })
    }
}

/// The temp files currently being written — each lane's `<out>.mzpeak.tmp`, the Agilent host's
/// `.bin` / `.part` — and msconvert's working directories (`true`), with the thread that registered
/// each, for [`install_tmp_panic_hook`].
static TMP_IN_FLIGHT: std::sync::Mutex<Vec<(std::thread::ThreadId, PathBuf, bool)>> =
    std::sync::Mutex::new(Vec::new());

/// Register a temp file with the panic-hook sweep without owning it: the Agilent host's `.bin` and
/// `.part`, which another process writes and `agilent.rs` removes on every ordinary exit. Under
/// `panic = "abort"` no `Drop` runs, so the sweep is what removes them — 16 B/point of the run,
/// gigabytes. [`TmpGuard::forget_path`] unregisters it.
fn track_tmp_in_flight(path: &Path) {
    TmpGuard::register(path, false);
}

/// Owns a lane's `<out>.mzpeak.tmp` until the archive is renamed into place, and removes it on
/// every other exit: an `Err` unwinding out of the lane (the guard's `Drop`), or a panic — the
/// release profile is `panic = "abort"`, so no destructor runs on a panic and the panic hook
/// sweeps [`TMP_IN_FLIGHT`] instead. Before this a failed peak-writer open (which panics since
/// 0.9.5) or any writer error left a partial `.tmp` beside the missing output.
///
/// Declare it BEFORE the `File::create` of the tmp so it is dropped after the writer that owns
/// the handle (Windows cannot unlink an open file). The rename itself lives in [`Self::finish`];
/// it and [`Self::discard`] (a scratch archive removed quietly) are the only ways to disarm the
/// guard. The existing output-path guards (`--force`, the in-place / nested-output refusals in
/// `run`) are untouched: this never removes anything but its own `.tmp`.
struct TmpGuard {
    path: PathBuf,
}

impl TmpGuard {
    fn new(path: &Path) -> Self {
        track_tmp_in_flight(path);
        Self { path: path.to_path_buf() }
    }

    /// The tmp file, for a read of what has been written to it so far.
    fn path(&self) -> &Path {
        &self.path
    }

    /// Put `path` in the panic hook's sweep; `dir` for a directory to remove with its contents,
    /// which only [`msconvert_dir`] registers, having just created it. A tmp file path is only ever
    /// unlinked: a directory already standing at `<out>.mzpeak.tmp` is not this run's to remove.
    fn register(path: &Path, dir: bool) {
        if let Ok(mut v) = TMP_IN_FLIGHT.lock() {
            v.push((std::thread::current().id(), path.to_path_buf(), dir));
        }
    }

    /// Rename the finished tmp onto `output`; on success nothing is left to remove.
    fn finish(mut self, output: &Path) -> Result<()> {
        // A failed rename drops `self` through `?`, which removes the tmp.
        fs::rename(&self.path, output).with_context(|| format!("finalizing {}", output.display()))?;
        let path = std::mem::take(&mut self.path);
        Self::forget_path(&path);
        std::mem::forget(self);
        Ok(())
    }

    /// Remove the tmp without the "removed incomplete" warning, for a scratch archive that did its
    /// job: the encoding pre-scan's trials, which warned on every Waters conversion (review
    /// 2026-09-30).
    fn discard(mut self) {
        let path = std::mem::take(&mut self.path);
        Self::forget_path(&path);
        std::mem::forget(self);
        if let Err(e) = fs::remove_file(&path) {
            log::warn!("could not remove {}: {e}", path.display());
        }
    }

    fn forget_path(path: &Path) {
        if let Ok(mut v) = TMP_IN_FLIGHT.lock() {
            v.retain(|(_, p, _)| p != path);
        }
    }

    fn remove_quietly(path: &Path, dir: bool) {
        // Only a directory registered as one (msconvert's working directory) goes with its contents.
        let removed = if dir { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match removed {
            Ok(()) => log::warn!("removed incomplete {}", path.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("could not remove incomplete {}: {e}", path.display()),
        }
    }
}

impl Drop for TmpGuard {
    fn drop(&mut self) {
        Self::forget_path(&self.path);
        Self::remove_quietly(&self.path, false);
    }
}

/// The temporary an mzML export is written to before the rename into place: `x.mzML` →
/// `x.mzML.tmp`, `x.mzML.gz` → `x.mzML.tmp.gz`. A trailing `.gz` stays LAST so `mzml_sink`, which
/// picks the gzip encoder from the name it is handed, still sees it. Until 0.9.13 the four mzML
/// export sites created the final path directly, so a failure left a partial file and under
/// `--force` had already destroyed the previous output — the atomic-output protection every mzPeak
/// lane had (`TmpGuard`) and none of the mzML ones did.
fn mzml_tmp_path(output: &Path) -> PathBuf {
    let (stem, suffix) = if has_gz_suffix(output) {
        (output.with_extension(""), ".tmp.gz")
    } else {
        (output.to_path_buf(), ".tmp")
    };
    let mut s = stem.into_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Remove the in-flight `.tmp` files (see [`TmpGuard`]): all of them when `all`, otherwise only
/// those the calling thread registered. Called from the panic hook, so it must not block: a lock
/// held by the panicking thread (it never is — the registry is locked only inside `TmpGuard`
/// push/retain) would deadlock a plain `lock()`, and a poisoned one is still usable.
fn sweep_tmp_in_flight(all: bool) {
    let me = std::thread::current().id();
    let mut guard = match TMP_IN_FLIGHT.try_lock() {
        Ok(v) => v,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let (mine, rest): (Vec<_>, Vec<_>) =
        std::mem::take(&mut *guard).into_iter().partition(|(t, _, _)| all || *t == me);
    *guard = rest;
    drop(guard);
    for (_, p, dir) in mine {
        TmpGuard::remove_quietly(&p, dir);
    }
}

/// Chain a sweep of the in-flight tmp files onto the default panic hook. Under `panic = "abort"`
/// (the release profile) this is the only code that runs between the panic message and the
/// process exit, so it sweeps every registered tmp — the ims-compact lane's writer thread can be
/// the one panicking while the main thread holds the guard. Under `panic = "unwind"` (the test
/// profile) the guards' `Drop` already cleans up as the stack unwinds, so the hook only sweeps
/// the panicking thread's own entries — a caught panic in one test must not remove the tmp of a
/// conversion running on another thread of the same process.
fn install_tmp_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        sweep_tmp_in_flight(cfg!(panic = "abort"));
    }));
}

fn main() {
    // mzdata's PSI-MS vocabulary: the copy embedded in this binary. The vendored writer asks for it
    // through `MSVocabulary::init()`, which first looks for an on-disk cache — normally absent — and
    // logs two ERROR lines on every conversion before falling back to this same copy (since 0.14.0).
    // Filling the singleton here silences that and keeps the vocabulary the one this binary was
    // built with, whatever cache a host may have.
    mzdata::params::MSVocabulary::init_static();

    // mzdata's Thermo reader panics on an unrecognized instrument model by default; downgrade to a
    // warning so a newer Astral/firmware doesn't hard-crash the converter. User override respected.
    if std::env::var_os("MZDATA_IGNORE_UNKNOWN_INSTRUMENT").is_none() {
        unsafe { std::env::set_var("MZDATA_IGNORE_UNKNOWN_INSTRUMENT", "ignore") };
    }

    install_tmp_panic_hook();
    let cli = Cli::parse();
    // `--row-group-rows` / `--row-group-mb` are the CLI spelling of the writer's environment knobs,
    // which every lane already reads; set before any writer is built.
    if let Some(n) = cli.row_group_rows {
        unsafe { std::env::set_var("MZPC_ROW_GROUP_ROWS", n.to_string()) };
    }
    if let Some(mb) = cli.row_group_mb {
        unsafe { std::env::set_var("MZPC_ROW_GROUP_MB", mb.to_string()) };
    }
    // Thermo .raw reading self-hosts a .NET runtime (RawFileReader targets net8.0). Allow
    // roll-forward to a newer installed major (9/10) unless the user pinned it — for THERMO input
    // only. It was set for every input until 0.9.12, which overrode the Shimadzu glue's own
    // `rollForward: LatestMinor` (ShimadzuGlue.runtimeconfig.json): on a host with .NET 9 that
    // hoists the glue onto a runtime where the BinaryFormatter path it needs no longer exists.
    // SAFETY: set once at startup, before any threads/readers exist.
    if is_thermo_raw(&cli.input) && std::env::var_os("DOTNET_ROLL_FORWARD").is_none() {
        unsafe { std::env::set_var("DOTNET_ROLL_FORWARD", "LatestMajor") };
    }
    // Settings resolve BEFORE logging is initialised: `verbose` / `quiet` are config-file keys too
    // (0.9.13), so the log level is only known once the file has been merged. A config that fails
    // to parse is reported through the same `error:` line as every other failure.
    let cfg = match Settings::resolve(&cli) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(exit::GENERIC);
        }
    };
    let _ = REPRESENTATION.set(cfg.representation);
    let _ = REPRESENTATION_LEVELS.set(cfg.representation_levels.clone());
    let _ = SCIEX_SAMPLE.set(cfg.sample);
    init_logging(cfg.verbose, cfg.quiet);
    // Inert-flag warnings MUST come after init_logging: log::warn! against the uninitialized
    // default logger is a silent no-op, which is precisely the failure mode these warn about.
    // (The --representation warning below was emitted before init_logging from the day it was
    // added, i.e. never actually printed — found when the TDF warning under it also stayed silent.)
    //
    // Two readers honour a representation choice: Shimadzu `.lcd` (both output formats) and Bruker
    // BAF (`bruker_baf.rs`, mzPeak output; its `--to mzml` branch opens the reader without it).
    // Every other vendor ABI hands back one array pair per scan, and the mzML/imzML reader takes
    // whatever the file declares. Setting the flag anywhere else would otherwise look effective and
    // do nothing. (The old text named only Shimadzu, so a BAF user was told a working flag was
    // ignored.)
    if cfg.representation != RepresentationArg::Both
        && !representation_is_honoured(&cli.input, cfg.output_format)
    {
        log::warn!(
            "--representation is only honored for Shimadzu .lcd input and (mzPeak output only) \
             Thermo .raw and Bruker BAF .d; ignoring it for {}",
            cli.input.display()
        );
    }
    // The BAF reader picks one representation for the whole run, so it cannot honour a per-level one.
    #[cfg(any(windows, target_os = "linux"))]
    if !cfg.representation_levels.is_empty() && is_baf_dir(&cli.input) {
        log::warn!("--representation-levels is not honored for Bruker BAF .d: --representation applies to every level");
    }
    // Partial-flag honesty for the TDF mobility knob: the ims-compact reader (`bruker_native`)
    // honours it for arrays and params alike, and the lossy `--no-ims-compact` path honours it for
    // the precursor/scan/window-limit PARAMS (`bruker_native::TdfMobilityRemap`, so both lanes
    // write the same selected-ion 1/K0 either way) — but that path's mobility ARRAYS come from
    // mzdata's TDF reader, whose own ModelType-2 tims calibration is unconditional (`im_enabled` is
    // hard-coded true in mzdata 0.66's CalibrationParameters::from_sql) and cannot be switched.
    // An mzML output is another matter: both flags are inert there, and the lane says so
    // (`inert_flags_for`).
    if !cfg.tims_recalibration && cfg.no_ims_compact && cfg.output_format != OutputFormat::Mzml {
        log::warn!(
            "--no-tims-recalibration with --no-ims-compact: precursor/scan/window 1/K0 params stay \
             on timsrust's linear approximation (as in the ims-compact lane), but the mobility \
             arrays still come from mzdata's own ModelType-2 calibration — the flag cannot switch \
             those"
        );
    }

    let code = match run(&cli, &cfg) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            if e.downcast_ref::<UnsupportedVendor>().is_some() {
                exit::UNSUPPORTED
            } else {
                exit::GENERIC
            }
        }
    };
    std::process::exit(code);
}

/// Does this input (and output format) reach a reader that acts on `--representation`? Shimadzu
/// `.lcd` on both output formats; Bruker BAF on mzPeak output only (`convert_to_mzml` opens the
/// BAF reader without a representation).
fn representation_is_honoured(input: &Path, output_format: OutputFormat) -> bool {
    if is_lcd(input) {
        return true;
    }
    if mzdata_reads_thermo_raw(input) {
        return output_format == OutputFormat::Mzpeak;
    }
    #[cfg(any(windows, target_os = "linux"))]
    if is_baf_dir(input) {
        return output_format == OutputFormat::Mzpeak;
    }
    let _ = output_format;
    false
}

/// An explicit `-v` / `-q` WINS over `RUST_LOG`; the environment is consulted only when neither
/// flag was given (default `info`). `default_filter_or` did the opposite — it is a fallback, so
/// `RUST_LOG=warn mzpeak-convert -q` kept printing warnings while the help text promised silence.
fn init_logging(verbose: u8, quiet: bool) {
    let mut builder = if quiet || verbose > 0 {
        let level = if quiet {
            "error"
        } else if verbose == 1 {
            "debug"
        } else {
            "trace"
        };
        let mut b = env_logger::Builder::new();
        b.parse_filters(level);
        b
    } else {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
    };
    builder.format_timestamp(None).init();
}

/// Refuse to run a diagnostic lever that writes NO archive when the user asked for one. Each of
/// these replaces the conversion: before this, `MZPC_DUMP_IM_TABLE= mzpeak-convert run.d -o out.mzpeak`
/// printed a table, exited 0 and never mentioned that `out.mzpeak` did not exist — an inherited
/// shell variable could silently turn a batch of conversions into a batch of nothing.
fn refuse_diagnostic_with_output(lever: &str, output: Option<&Path>) -> Result<()> {
    if let Some(out) = output {
        bail!(
            "{lever} is set: this is a diagnostic that prints to stdout and writes NO archive, but \
             --output {} was requested. Unset {lever} for a real conversion, or drop -o to run the \
             diagnostic.",
            out.display()
        );
    }
    Ok(())
}

fn run(cli: &Cli, cfg: &Settings) -> Result<i32> {
    // An input that is not there is reported as that, before any lane looks at its name: a missing
    // `x.raw` went to the Thermo reader, whose .NET host then failed to start and said so ("It was
    // not possible to find a compatible framework version"), and nothing said the path was wrong.
    if let Err(e) = fs::metadata(&cli.input) {
        bail!("input {}: {e}", cli.input.display());
    }
    // Diagnostic: dump the scan→1/K0 table from timsrust (and the Bruker SDK where available) so the
    // two mobility calibrations can be compared scan-by-scan. Bypasses normal conversion.
    if env_flag("MZPC_DUMP_IM_TABLE") == Some(true) {
        refuse_diagnostic_with_output("MZPC_DUMP_IM_TABLE", cfg.output.as_deref())?;
        dump_im_table(&cli.input)?;
        return Ok(exit::OK);
    }
    // Diagnostic: dump decoded Agilent profile spectra (mz_min/delta come pre-folded into the grid;
    // we report sum, nnz, first/last (k,v), max v) so the pure-Rust MSProfile.bin decode can be
    // validated byte-exact against the `rainbow` reference. Bypasses conversion.
    if env_flag("MZPC_DUMP_AGILENT_PROFILE") == Some(true) {
        refuse_diagnostic_with_output("MZPC_DUMP_AGILENT_PROFILE", cfg.output.as_deref())?;
        dump_agilent_profile(&cli.input)?;
        return Ok(exit::OK);
    }
    // Diagnostic: `MZPC_SHIMADZU_PROBE=N` dumps the first N spectra of a `.lcd` as JSON lines. It
    // used to live inside the Shimadzu lane, which only runs with `-o` — so it always swallowed
    // the requested archive — and it parsed a non-numeric value as 10. Now: a value that is not a
    // count is an error, and like the two dumps above it refuses to shadow an `--output`.
    if let Some(raw) = std::env::var_os("MZPC_SHIMADZU_PROBE").filter(|v| !v.to_string_lossy().trim().is_empty()) {
        // An EMPTY value is "unset", like every other lever (`env_flag`, MZPC_TDF_SDK_GOLDEN); only
        // a value that is present and not a count is an error.
        let raw = raw.to_string_lossy();
        let n: usize = raw.trim().parse().map_err(|_| {
            anyhow!(
                "MZPC_SHIMADZU_PROBE={raw:?} is not a spectrum count; set it to the number of \
                 spectra to probe (e.g. 10), or unset it"
            )
        })?;
        refuse_diagnostic_with_output("MZPC_SHIMADZU_PROBE", cfg.output.as_deref())?;
        return shimadzu_probe_lever(&cli.input, n).map(|()| exit::OK);
    }

    // Published out-of-band like `--representation` (see NO_MZ_LATTICE): from the RESOLVED setting,
    // so a config-file `no_mz_lattice: true` counts as much as the flag.
    let _ = NO_MZ_LATTICE.set(cfg.no_mz_lattice);
    let _ = KEEP_ZERO_RUNS.set(cfg.keep_zero_runs);
    let _ = LOSSLESS.set(cfg.lossless);
    let _ = FORCE.set(cfg.force);
    let _ = KEEP_CONTACT.set(cfg.keep_contact);
    let verbose = cfg.verbose > 0;

    // Inspection report: always when there is no output (the whole job is "inspect"), and also as a
    // verbose extra during a real conversion. As an extra it opens no native vendor reader (see
    // `native_inspect_skip`) and cannot fail the run: its error becomes a `note:` line.
    if verbose || cfg.output.is_none() {
        let skip_native = native_inspect_skip(cfg.output.is_some(), cfg.via_msconvert);
        if let Err(e) = report_inspect(&cli.input, skip_native) {
            if cfg.output.is_none() {
                return Err(e);
            }
            println!("note:          inspection failed: {e:#}");
        }
    }
    let Some(output) = cfg.output.clone() else {
        return Ok(exit::OK); // no --output: nothing written, just the report above
    };

    // REFUSE to write over the input. Every lane opens the source and then truncates the output, so
    // `-o` pointing back at the input destroys it — with `--force` this silently ate a 120 MB archive
    // and still failed the conversion, leaving nothing. Compare device+inode rather than the path
    // text so a symlink, a hardlink, or `./x` vs `x` cannot slip past.
    // A `.d` / `.raw` input is a DIRECTORY: an output inside it overwrites a vendor member
    // (`-o Run.d/analysis.tsf`) or gets swept up by vendor preservation while it is still being
    // written (`-o Run.d/out.mzpeak` → the archive streams itself in until the disk fills). Checked
    // before the exists() test below because the self-embedding case starts from a fresh path.
    if cli.input.is_dir() {
        let out_dir = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if let (Ok(root), Ok(dir)) = (fs::canonicalize(&cli.input), fs::canonicalize(out_dir)) {
            if dir.starts_with(&root) {
                bail!(
                    "output {} is inside the input directory {} — refusing (it would overwrite a \
                     vendor file, or be embedded into itself by vendor preservation). Write outside \
                     the input.",
                    output.display(),
                    cli.input.display()
                );
            }
        }
    }

    if output.exists() {
        #[cfg(unix)]
        let same = match (fs::metadata(&cli.input), fs::metadata(&output)) {
            (Ok(a), Ok(b)) => {
                use std::os::unix::fs::MetadataExt;
                a.dev() == b.dev() && a.ino() == b.ino()
            }
            _ => false,
        };
        // ponytail: no inode on Windows — canonicalized paths catch symlinks/`./x` but not hardlinks.
        #[cfg(not(unix))]
        let same = match (fs::canonicalize(&cli.input), fs::canonicalize(&output)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        if same {
            bail!(
                "output {} is the same file as the input — refusing to overwrite the source \
                 (conversion reads the input while writing the output, so this destroys it). \
                 Write to a different path, then replace the original.",
                output.display()
            );
        }
    }

    // `--sample` picks one sample of a multi-sample SciEX `.wiff`, on every lane that reads one; any
    // other input holds one run, and there it is as inert as the flags `inert_flags_for` lists.
    if cfg.given.contains(&"--sample") && !is_wiff(&cli.input) {
        log::warn!(
            "--sample is inert on {}: only a SciEX .wiff holds several samples, so it cannot change \
             the output",
            cli.input.display()
        );
    }

    // `--pixel-size`, for every lane that writes an imaging grid (`imaging::user_pixel_size`).
    imaging::set_user_pixel_size(cfg.pixel_size);

    // mzPeak input → filter path. A `.mzpeak` (or any ZIP with mzpeak_index.json) cannot be read by
    // mzdata; instead of the convert lanes below, route to the mzPeak→mzPeak filter (RT / MS-level /
    // aux drop+inject). This supersedes the old "mzdata can't read it" error.
    if filter::is_mzpeak_input(&cli.input) {
        let lane = if cfg.output_format == OutputFormat::Mzml { Lane::FilterToMzml } else { Lane::Filter };
        refuse_unsupported_flags(lane, cfg)?;
        if output.exists() && !cfg.force {
            bail!("output {} exists (use --force to overwrite)", output.display());
        }
        // Both lanes refuse an archive written with the removed per-scan TOF delta encoding
        // ([`reject_legacy_tof_delta`]), each from the index it has parsed for itself.
        // `--no-vendor` strips the embedded vendor data on the filter path too — same effect as
        // `--drop-aux 'vendor*'` (the glob's `*` spans `/`, so it also catches `vendor/…` side-files).
        // (It is moot for mzML output — vendor facets aren't carried into mzML at all.)
        let mut drop_aux = cfg.drop_aux.clone();
        if cfg.no_vendor {
            drop_aux.push("vendor*".to_string());
        }
        let opts = filter::FilterOpts {
            rt: cfg.rt.as_deref().map(filter::parse_rt).transpose()?,
            ms_levels: cfg.ms_level.clone(),
            drop_aux,
            images: cfg.image.clone(),
            sdrf: cfg.sdrf.clone(),
            pixel_size: cfg.pixel_size,
        };
        // mzML output: read the `.mzpeak` with the sync reader (which decodes every buffer transform,
        // incl. the timsTOF tof→m/z) and write the RT / MS-level survivors to a real mzML — the "slice
        // to a narrow RT window then hand the small mzML to a search engine" workflow. Otherwise the
        // filter writes a new `.mzpeak` (aux drop/inject + spectrum-level filtering).
        if cfg.output_format == OutputFormat::Mzml {
            filter_mzpeak_to_mzml(&cli.input, &output, &opts)
                .with_context(|| format!("filtering {} to mzML", cli.input.display()))?;
            return Ok(exit::OK);
        }
        filter::run(&cli.input, &output, &opts)
            .with_context(|| format!("filtering {}", cli.input.display()))?;
        log::info!("wrote {}", output.display());
        return Ok(exit::OK);
    }

    // Past this point the input is a RAW/exchange format, not a `.mzpeak` — and the spectrum filters
    // are implemented only on the mzPeak-input lane above. They used to be parsed and then silently
    // ignored: `mzpeak-convert run.mzML --ms-level 2 --rt 5-6` wrote the COMPLETE 3574-spectrum
    // archive and exited 0, so a user slicing a file got the whole thing and no indication. Refuse
    // instead — convert first, then filter the resulting archive.
    {
        let mut ignored: Vec<&str> = Vec::new();
        if cfg.rt.is_some() {
            ignored.push("--rt");
        }
        if !cfg.ms_level.is_empty() {
            ignored.push("--ms-level");
        }
        if !cfg.drop_aux.is_empty() {
            ignored.push("--drop-aux");
        }
        if !ignored.is_empty() {
            bail!(
                "{} apply only to a `.mzpeak` input (they filter an existing archive), but {} is a \
                 raw/exchange format. Convert it first, then filter the archive:\n  \
                 mzpeak-convert {} -o out.mzpeak\n  mzpeak-convert out.mzpeak -o filtered.mzpeak {}",
                ignored.join(", "),
                cli.input.display(),
                cli.input.display(),
                ignored.join(" …  ")
            );
        }
    }

    // Shimadzu `.lcd` stores m/z as scaled integers (fixed-point, 1e-4), so consecutive values are
    // near-constant integer deltas. Delta chunking is therefore strictly better than
    // numpress-linear on this vendor -- SMALLER, FASTER *and* exact, measured on two QTOF DIA runs:
    //
    //     default (numpress)  1,125 MB   102 s   m/z off the vendor lattice by up to 3.8e-3
    //     delta               818 MB      92 s   on the lattice to 3.7e-9
    //
    // Numpress-linear's floating-point prediction fights a fixed-point lattice: it both compresses
    // worse and fails to reproduce the vendor's integers (~1 ppb, below any instrument's accuracy,
    // but paid for with 27% more space). Its fidelity is data-dependent -- it IS exact on the
    // centroid mzML export of the same acquisition -- so this defaults per vendor, not globally.
    // The strategy requested here is provisional. `refine_chunking` swaps numpress-linear for
    // delta once real m/z has been sampled and found to sit on a fixed-point lattice --
    // superseding the `is_lcd()` guess this used to make, which was right about Shimadzu's NATIVE
    // lane and wrong about msconvert's mzML of the very same acquisition.
    let chunk = match cfg.layout {
        Layout::Point => None,
        Layout::Chunked if cfg.no_numpress => {
            Some(ChunkingStrategy::Delta { chunk_size: cfg.chunk_size })
        }
        Layout::Chunked => Some(ChunkingStrategy::NumpressLinear { chunk_size: cfg.chunk_size }),
    };

    if output.exists() && !cfg.force {
        bail!("output {} exists (use --force to overwrite)", output.display());
    }

    // mzML output: a separate, simpler lane. It bypasses every mzPeak-specific encoder (ims-compact,
    // TOF-grid, chunking, byte-plane, vendor side-file embedding) and just streams the read spectra
    // into an mzML via the mzdata writer. `--via-msconvert` already yields mzML, so route it straight
    // to the output path in that case.
    if cfg.output_format == OutputFormat::Mzml {
        refuse_unsupported_flags(Lane::MzmlExport, cfg)?;
        convert_to_mzml(&cli.input, &output, cfg.via_msconvert, cfg.msconvert_path.as_deref())
            .with_context(|| format!("converting {} to mzML", cli.input.display()))?;
        return Ok(exit::OK);
    }

    // The Bruker SDK path (opt-in) reads TDF/TSF via timsdata and supersedes both ims-compact and the
    // pure-Rust readers for those inputs.
    let use_bruker_sdk = cfg.bruker_sdk && (is_tdf_dir(&cli.input) || is_tsf_dir(&cli.input));
    // ims-compact is the DEFAULT for Bruker timsTOF (TDF); --no-ims-compact (or --bruker-sdk) falls
    // back to f64 m/z.
    let use_ims_compact = is_tdf_dir(&cli.input) && !cfg.no_ims_compact && !use_bruker_sdk;
    // The SDK decoder ALSO has the raw tof index, so it can emit the same ims-compact integer-tof
    // layout — use it for TDF (unless --no-ims-compact) so newer timsTOF (5.1.x) that timsrust can't
    // decompress still gets the compact lossless format (+ byte-plane) instead of f64 m/z.
    let use_sdk_ims_compact = use_bruker_sdk && is_tdf_dir(&cli.input) && !cfg.no_ims_compact;

    let vendor = if cfg.no_vendor {
        None
    } else if use_ims_compact || (is_tsf_dir(&cli.input) && !use_bruker_sdk) {
        // The lossless ims-compact facet already encodes the exact signal, so drop the redundant raw
        // `*_bin` bulk binary by default (was ~39% of the TDF archive, a verbatim copy). The native
        // TSF lane stores every frame's m/z exactly since 0.17.0 (owner decision D9), so its
        // `analysis.tsf_bin` — 96 % of a TSF archive — is redundant there too; `--aux
        // 'analysis.tsf_bin=embed'` keeps it, and the drop is recorded in `vendor_files`.
        Some(vendor::VendorPolicy::load_lossless(None, &cfg.aux)?)
    } else {
        Some(vendor::VendorPolicy::load(None, &cfg.aux)?)
    };

    // Agilent FILE-DIRECT profile grid (pure Rust, no MHDAC/msconvert): when `--agilent-grid` is set
    // and the input is an Agilent `.d` with a non-empty `AcqData/MSProfile.bin`, read the integer
    // flight-time grid straight from the file and store `tof_index` + `{c0,c1}`. Cross-platform, so
    // it must run BEFORE `guard_unsupported_vendor` (which rejects Agilent `.d` off Windows).
    let use_agilent_grid = cfg.agilent_grid && is_agilent_d(&cli.input)
        && agilent_profile::has_profile(&cli.input);
    if cfg.agilent_grid && is_agilent_d(&cli.input) && !use_agilent_grid {
        log::warn!(
            "--agilent-grid: {} has no profile data (AcqData/MSProfile.bin is empty/absent); \
             centroid-only Agilent .d is not griddable — falling back to the standard path",
            cli.input.display()
        );
    }

    // Name the lane FIRST, then refuse any user-supplied option it would drop — one table
    // (`unsupported_flags_for`) instead of a warning here and a silent `&[]` there. Only then
    // dispatch, with the very same conditions.
    let lane = if use_agilent_grid {
        Lane::AgilentGrid
    } else if cfg.via_msconvert {
        Lane::ViaMsconvert
    } else if use_sdk_ims_compact {
        Lane::SdkImsCompact
    } else if use_bruker_sdk {
        Lane::BrukerSdk
    } else if use_ims_compact {
        Lane::ImsCompact
    } else if routes_to_vendor_reader(&cli.input) {
        Lane::VendorReader
    } else {
        Lane::Standard
    };
    refuse_unsupported_flags(lane, cfg)?;
    if let Some(note) = aux_inert_note(&cli.input, &cfg.given) {
        log::warn!("{note}");
    }

    match lane {
        Lane::AgilentGrid => {
            convert_agilent_grid(&cli.input, &output, cfg.zstd_level, vendor.as_ref(), cfg.chromatograms)
                .with_context(|| format!("file-direct Agilent-grid converting {}", cli.input.display()))?;
        }
        Lane::ViaMsconvert => {
            convert_via_msconvert(&cli.input, &output, chunk, cfg.zstd_level, cfg.msconvert_path.as_deref(), cfg.chromatograms, cfg.tof_grid, vendor.as_ref(), &cfg.image, cfg.sdrf.as_deref())
                .with_context(|| format!("converting {} via msconvert", cli.input.display()))?;
        }
        Lane::SdkImsCompact => {
            convert_ims_compact_sdk(&cli.input, &output, cfg.ims_zstd_level, vendor.as_ref(), cfg.chromatograms, cfg.ims_chunked, cfg.chunk_size)
                .with_context(|| format!("SDK ims-compact converting {}", cli.input.display()))?;
        }
        Lane::BrukerSdk => {
            convert_bruker_sdk(&cli.input, &output, chunk, cfg.zstd_level, vendor.as_ref(), cfg.chromatograms)
                .with_context(|| format!("converting {} via the Bruker timsdata SDK", cli.input.display()))?;
        }
        Lane::ImsCompact => {
            // Native ims-compact (direct timsrust) is the lossless default. When timsrust can't
            // decompress a frame — newer timsTOF (e.g. 5.1.x) writes a TDF binary it doesn't handle —
            // fall back to the mzdata reader interface (f64 m/z), which decodes those files. mzdata may
            // silently drop a truly-undecodable frame, so the fallback is loud. (Backlog: fix timsrust /
            // upstream a raw-TOF mode so ims-compact works on newer data through mzdata too.)
            ims_compact_with_fallback(
                &cli.input,
                || convert_ims_compact_archive(&cli.input, &output, cfg.ims_zstd_level, vendor.as_ref(), cfg.chromatograms, cfg.tims_recalibration, cfg.ims_chunked, cfg.chunk_size),
                |route| {
                    // The fallback IS the standard lane: its flags were checked against ims-compact,
                    // which honours `--ims-chunked`; the standard lane cannot, so say so now.
                    refuse_unsupported_flags(Lane::Standard, cfg)?;
                    guard_unsupported_vendor(&cli.input)?;
                    convert_file(&cli.input, &output, chunk, cfg.zstd_level, vendor.as_ref(), cfg.chromatograms, cfg.tof_grid, &cfg.image, cfg.sdrf.as_deref(), cfg.tims_recalibration, Some(route))
                        .with_context(|| format!("mzdata-fallback converting {}", cli.input.display()))
                },
            )?;
        }
        Lane::VendorReader | Lane::Standard => {
            guard_unsupported_vendor(&cli.input)?;
            convert_file(&cli.input, &output, chunk, cfg.zstd_level, vendor.as_ref(), cfg.chromatograms, cfg.tof_grid, &cfg.image, cfg.sdrf.as_deref(), cfg.tims_recalibration, None)
                .with_context(|| format!("converting {}", cli.input.display()))?;
        }
        // Both were dispatched above, before the raw-format guards.
        Lane::Filter | Lane::FilterToMzml | Lane::MzmlExport => unreachable!("dispatched earlier in run()"),
    }

    log::info!("wrote {}", output.display());
    Ok(exit::OK)
}

/// The timsTOF default lane with its fallback. Native ims-compact (direct timsrust) runs first; when
/// it cannot decompress a frame (newer timsTOF, e.g. 5.1.x, writes a TDF binary timsrust does not
/// handle) the mzdata reader converts the run instead (f64 m/z), and that archive names its route
/// in `conversion_route` together with the error that forced it. Any other native error is the
/// lane's own. The recorded argv is the same on both routes, so until this block a fallback archive
/// was recognisable only by what it lacks (review M35).
fn ims_compact_with_fallback(
    input: &Path,
    native: impl FnOnce() -> Result<()>,
    fallback: impl FnOnce((String, serde_json::Value)) -> Result<()>,
) -> Result<()> {
    match native() {
        Ok(()) => Ok(()),
        Err(e) if format!("{e:#}").to_lowercase().contains("decompress") => {
            // mzdata may silently drop a truly undecodable frame, so the fallback is loud.
            log::warn!(
                "native ims-compact failed on {} ({e}); falling back to the mzdata reader (f64 m/z, larger; may skip any frame even mzdata can't decode)",
                input.display()
            );
            fallback(conversion_route_block("mzdata-fallback", "mzdata", Some(&format!("{e:#}"))))
        }
        Err(e) => Err(e).with_context(|| format!("ims-compact converting {}", input.display())),
    }
}

/// The `conversion_route` index block: which timsTOF route built the archive (`ims-compact` read by
/// `timsrust` or `timsdata`, or the `mzdata-fallback`) and, for the fallback, why.
fn conversion_route_block(route: &str, reader: &str, reason: Option<&str>) -> (String, serde_json::Value) {
    let mut block = serde_json::json!({"route": route, "reader": reader});
    if let Some(reason) = reason {
        block["reason"] = serde_json::json!(reason);
    }
    ("conversion_route".to_string(), block)
}

/// The conversion lane `run` selected, named so [`unsupported_flags_for`] can say which
/// user-supplied options that lane would drop. Selection and dispatch use the same conditions;
/// the enum only exists so the refusal happens BEFORE any reader is opened.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Lane {
    /// `.mzpeak` input → re-packed `.mzpeak` (RT / MS-level / aux filter, SDRF inject, image inject
    /// into an imaging archive).
    Filter,
    /// `.mzpeak` input → mzML export of the surviving spectra.
    FilterToMzml,
    /// Raw/exchange input → plain mzML (`--to mzml`): no mzPeak encoder runs.
    MzmlExport,
    /// `--agilent-grid`: file-direct Agilent profile grid.
    AgilentGrid,
    /// `--via-msconvert`: msconvert → temp mzML → the standard mzML lane.
    ViaMsconvert,
    /// `--bruker-sdk` on a TDF: SDK-decoded ims-compact.
    SdkImsCompact,
    /// `--bruker-sdk` on a TSF, or a TDF under `--no-ims-compact`: SDK-decoded f64.
    BrukerSdk,
    /// The default timsTOF lane: native (timsrust) ims-compact.
    ImsCompact,
    /// `convert_file` routed to a native vendor reader (TSF / BAF / Agilent / wiff / Waters / .lcd).
    VendorReader,
    /// `convert_file` on the mzdata path (mzML / imzML / Thermo `.raw` / TDF f64): honours everything
    /// but `--ims-chunked`. Also the ims-compact lane's fallback for a TDF timsrust cannot decompress.
    Standard,
}

impl Lane {
    /// How the refusal names the lane, and what the user can do instead.
    fn describe(self) -> (&'static str, &'static str) {
        match self {
            Lane::Filter => (
                "the .mzpeak filter lane (an existing archive is re-packed, not re-encoded)",
                "these options shape a conversion from a raw/exchange format; drop them here, or \
                 re-convert from the source with them",
            ),
            Lane::FilterToMzml => (
                "the .mzpeak → mzML export",
                "mzML carries none of what these options control; drop them",
            ),
            Lane::MzmlExport => (
                "the --to mzml export (plain mzML through the mzdata writer; no mzPeak encoder, \
                 no embedding)",
                "drop them, or write a .mzpeak instead",
            ),
            Lane::AgilentGrid => (
                "the --agilent-grid file-direct lane",
                "drop them, or drop --agilent-grid; an SDRF can be added afterwards with a second \
                 run on the archive (`mzpeak-convert out.mzpeak -o with.mzpeak --sdrf …`), an image \
                 cannot: an Agilent run has no pixel positions to place it on",
            ),
            Lane::ViaMsconvert => (
                "the --via-msconvert lane (the intermediate mzML is the source, so no vendor \
                 side-file is embedded)",
                "drop --aux, or convert natively where a reader exists",
            ),
            Lane::SdkImsCompact => (
                "the --bruker-sdk ims-compact lane",
                "drop --bruker-sdk (the native timsTOF lane honours --ims-chunked, \
                 --no-tims-recalibration and --pixel-size), and add them with a second run on the archive: \
                 `mzpeak-convert out.mzpeak -o with.mzpeak --image … --sdrf …` (--image only when \
                 the archive is imaging, a MALDI run)",
            ),
            Lane::BrukerSdk => (
                "the --bruker-sdk f64 lane",
                "drop --bruker-sdk (the native lanes honour them), or drop the options; --image/--sdrf, \
                 and --pixel-size on an imaging archive, can be added with a second \
                 run on the archive: `mzpeak-convert out.mzpeak -o with.mzpeak --image … --sdrf …` \
                 (--image only when the archive is imaging, a MALDI run)",
            ),
            Lane::ImsCompact => (
                "the timsTOF ims-compact lane",
                "convert first, then add them on the archive: \
                 `mzpeak-convert out.mzpeak -o with.mzpeak --image … --sdrf …` (--image only when \
                 the archive is imaging, a MALDI run)",
            ),
            Lane::VendorReader => (
                "the native vendor-reader lane",
                "convert first, then add them on the archive: \
                 `mzpeak-convert out.mzpeak -o with.mzpeak --image … --sdrf …` (--image only when \
                 the archive is imaging: a Bruker MALDI or Waters imaging run)",
            ),
            Lane::Standard => ("the standard lane", ""),
        }
    }
}

/// Options a lane would DROP: the user asked for something — an embedded file, a backend, a
/// layout — and the archive would come out without it, exit 0, no notice (`--sdrf` on the
/// ims-compact lane wrote an archive with no SDRF and no message). `run` REFUSES these. Options a
/// lane merely has no use for belong in [`inert_flags_for`], not here: refusing `--no-numpress` on
/// a timsTOF `.d` — whose integer-axis facet never used numpress — punished a plausible lossless
/// invocation for a flag that could not have changed the output.
fn dropped_flags_for(lane: Lane) -> &'static [&'static str] {
    match lane {
        // Re-packs Parquet members verbatim: nothing the convert flags name is lost, only unused.
        Lane::Filter => &[],
        // mzML cannot carry an embedded image/SDRF/aux member at all; `--pixel-size` writes an
        // archive's grid and its declaration, which an mzML has no transformations list for.
        Lane::FilterToMzml => &["--image", "--sdrf", "--aux", "--pixel-size"],
        // The mzML dispatch runs before SDK selection, so `--bruker-sdk` picks a backend the export
        // never consults — that is a choice silently overridden, not an inert flag.
        Lane::MzmlExport => &["--image", "--sdrf", "--aux", "--bruker-sdk", "--pixel-size"],
        // `--keep-zero-runs`: the file-direct reader leaves the zero samples out of its point lists
        // itself (`agilent:drop-zero-samples`), so the archive would come out without them. An
        // Agilent profile `.d` is no imaging run: `--pixel-size` has no grid there.
        Lane::AgilentGrid => &["--image", "--sdrf", "--via-msconvert", "--keep-zero-runs", "--pixel-size"],
        // Lane selection puts msconvert before every native backend, so these four would be
        // silently overridden — the user chose a reader and gets a different one.
        Lane::ViaMsconvert => &["--aux", "--bruker-sdk", "--no-ims-compact", "--ims-chunked", "--no-ims-chunked", "--no-tims-recalibration"],
        // The SDK lanes mark no MALDI run imaging and write no pixel grid: `--pixel-size` would size
        // nothing (the native lanes write the grid, and the archive can be sized afterwards).
        Lane::SdkImsCompact => &["--image", "--sdrf", "--no-tims-recalibration", "--pixel-size"],
        Lane::BrukerSdk => &["--image", "--sdrf", "--ims-chunked", "--no-ims-chunked", "--no-tims-recalibration", "--pixel-size"],
        Lane::ImsCompact => &["--image", "--sdrf"],
        Lane::VendorReader => &["--image", "--sdrf"],
        Lane::Standard => &[],
    }
}

/// Options that cannot change a lane's output. The user is told, once, and the run proceeds: an
/// inert flag is not a lost one. Kept apart from [`dropped_flags_for`] so the two questions —
/// "would data go missing?" and "does this flag do anything here?" — never share a list again.
fn inert_flags_for(lane: Lane) -> &'static [&'static str] {
    const CODEC: &[&str] = &["--layout", "--no-numpress", "--no-mz-lattice", "--chunk-size", "--zstd-level"];
    match lane {
        // `--keep-contact`: an archive carries the contacts its index holds, or none; the flag
        // decided that when the archive was written.
        Lane::Filter => &[
            "--layout", "--no-numpress", "--keep-zero-runs", "--keep-contact", "--no-mz-lattice", "--chunk-size", "--zstd-level",
            "--no-ims-compact", "--representation", "--ims-chunked", "--no-ims-chunked", "--bruker-sdk",
            "--no-tims-recalibration", "--no-chromatograms", "--aux", "--tof-grid", "--agilent-grid",
            "--via-msconvert", "--msconvert-path",
        ],
        Lane::FilterToMzml => &[
            "--layout", "--no-numpress", "--keep-zero-runs", "--keep-contact", "--no-mz-lattice", "--chunk-size", "--zstd-level",
            "--no-ims-compact", "--representation", "--ims-chunked", "--no-ims-chunked", "--bruker-sdk",
            "--no-tims-recalibration", "--no-chromatograms", "--tof-grid", "--agilent-grid",
            "--via-msconvert", "--msconvert-path",
        ],
        // `--no-tims-recalibration` stays inert here although a TDF's mobility params go through the
        // same remap as the `--no-ims-compact` archive's (`tdf_mzml_description`): the arrays come
        // from mzdata's model whatever the flag says, and an mzML whose window limits sat on
        // timsrust's linear map would contradict its own arrays (9 % of the MS2 peaks of a
        // diaPASEF run outside their window), which a precursor-assigning reader cannot see.
        Lane::MzmlExport => &[
            "--layout", "--no-numpress", "--keep-zero-runs", "--no-mz-lattice", "--chunk-size", "--zstd-level",
            "--no-ims-compact", "--ims-chunked", "--no-ims-chunked", "--no-tims-recalibration", "--no-chromatograms",
            "--tof-grid", "--agilent-grid",
        ],
        Lane::AgilentGrid => &["--layout", "--no-numpress", "--chunk-size"],
        // `--keep-zero-runs`: a timsTOF frame holds the detector's hits, no zero-intensity point.
        Lane::SdkImsCompact | Lane::ImsCompact => &["--layout", "--no-numpress", "--keep-zero-runs"],
        // No chunked TOF layout off the timsTOF ims-compact lane — which falls back to `Standard`
        // on a TDF timsrust cannot decompress, and checks this list again when it does.
        Lane::VendorReader | Lane::Standard => &["--ims-chunked", "--no-ims-chunked"],
        Lane::ViaMsconvert | Lane::BrukerSdk => &[],
        #[allow(unreachable_patterns)]
        _ => CODEC,
    }
}

/// `--lossless` under `$MZPC_MAX_SPECTRA`: refused, whether or not the cap would bite. The cap
/// stops the conversion after `n` spectra and disables `assert_source_complete`, and the post-write
/// check only compares what was stored with what the lane was handed, so a capped archive would
/// pass it while holding a part of the input.
fn lossless_refuses_a_cap(cap: Option<usize>) -> Result<()> {
    match cap {
        Some(n) => bail!(
            "--lossless conflicts with MZPC_MAX_SPECTRA={n}: a capped conversion stops after {n} \
             spectra with the completeness check off, and --lossless promises every point of the \
             input. Unset MZPC_MAX_SPECTRA, or convert without --lossless."
        ),
        None => Ok(()),
    }
}

/// Refuse, in the style of the `--rt`/`--ms-level` refusal above, when the user supplied an option
/// the selected lane would DROP; warn, once, for options that are merely inert there. Both are
/// checked against `Settings::given` — what was passed on the command line — never against
/// defaults or a config profile.
fn refuse_unsupported_flags(lane: Lane, cfg: &Settings) -> Result<()> {
    let given = |list: &'static [&'static str]| -> Vec<&'static str> {
        list.iter().copied().filter(|f| cfg.given.contains(f)).collect()
    };
    let (name, remedy) = lane.describe();
    // `--lossless` (config `lossless: true` included: it is a promise about the archive, not a
    // codec preference) holds on the standard lane's mzML and imzML inputs, where the stored signal
    // is checked against what the file declares. Everywhere else it is refused, not approximated.
    if cfg.lossless && lane != Lane::Standard {
        bail!(
            "--lossless is not available on {name}: it is checked for mzML and imzML inputs only, \
             and here the converter could not show that the stored signal equals the source bit \
             for bit. Convert without it (`transformations` and `fidelity` in the archive index \
             state what was changed and by how much){}.",
            match lane {
                Lane::ImsCompact | Lane::SdkImsCompact =>
                    "; this lane stores the vendor's integer TOF and scan indices as they are",
                Lane::ViaMsconvert => "; or run msconvert yourself and convert its mzML with --lossless",
                Lane::Filter | Lane::FilterToMzml => "; an existing archive is re-packed, never re-encoded",
                _ => "",
            }
        );
    }
    // A capped run stops early and switches the source-completeness check off: the archive would
    // be exact in what it holds and silent about what it lacks.
    if cfg.lossless {
        lossless_refuses_a_cap(max_spectra())?;
    }
    // mzML lanes produce a document, not an archive; say the right noun in the message.
    let product = match lane {
        Lane::FilterToMzml | Lane::MzmlExport => "output",
        _ => "archive",
    };
    let inert = given(inert_flags_for(lane));
    if !inert.is_empty() {
        log::warn!(
            "{} {} inert on {name}: {} cannot change the {product}",
            inert.join(", "),
            if inert.len() == 1 { "is" } else { "are" },
            if inert.len() == 1 { "it" } else { "they" },
        );
    }
    let dropped = given(dropped_flags_for(lane));
    if dropped.is_empty() {
        return Ok(());
    }
    bail!(
        "{} {} not honoured by {name}: the {product} would be written WITHOUT {} and exit 0. {remedy}.",
        dropped.join(", "),
        if dropped.len() == 1 { "is" } else { "are" },
        if dropped.len() == 1 { "it" } else { "them" },
    );
}

/// Would `convert_file` hand this input to a native vendor reader rather than the mzdata path?
/// Mirrors the dispatch at the top of `convert_file` (which is `cfg`-gated per reader) so `run`
/// can name the lane before anything is opened.
fn routes_to_vendor_reader(input: &Path) -> bool {
    #[allow(unused_mut)]
    let mut vendor = is_tsf_dir(input);
    #[cfg(any(windows, target_os = "linux"))]
    {
        vendor = vendor || is_baf_dir(input);
    }
    #[cfg(windows)]
    {
        vendor = vendor
            || is_agilent_d(input)
            || is_wiff(input)
            || is_waters_raw(input)
            || is_lcd(input);
    }
    vendor
}

/// The `MZPC_SHIMADZU_PROBE` diagnostic behind the lever check in `run`: open the `.lcd` with the
/// resolved `--representation` and print the first `n` spectra. Off Windows the reader does not
/// exist, so the lever is an error there rather than a silently ignored one.
#[cfg(windows)]
fn shimadzu_probe_lever(input: &Path, n: usize) -> Result<()> {
    if !is_lcd(input) {
        bail!("MZPC_SHIMADZU_PROBE is set but {} is not a Shimadzu .lcd", input.display());
    }
    let rep = match representation() {
        RepresentationArg::Both => shimadzu::Representation::Both,
        RepresentationArg::Profile => shimadzu::Representation::Profile,
        RepresentationArg::Centroid => shimadzu::Representation::Centroid,
    };
    let reader = shimadzu::ShimadzuReader::open_with(input, rep)?;
    shimadzu_probe(&reader, n)
}

#[cfg(not(windows))]
fn shimadzu_probe_lever(input: &Path, _n: usize) -> Result<()> {
    bail!(
        "MZPC_SHIMADZU_PROBE is set, but the Shimadzu reader it probes only exists on Windows \
         (input {}); unset it here",
        input.display()
    );
}

/// True for a Bruker timsTOF TDF `.d` (folder with `analysis.tdf`).
/// True when `dir/<name>` exists AND is a non-empty file.
///
/// Existence alone is not enough to claim a vendor format. Real corpora carry **zero-byte** stubs
/// left by partial downloads or archive extraction: an Agilent `.d` with a 0-byte `analysis.tdf`
/// beside its `AcqData/` was routed to the Bruker TDF lane and hard-failed with
/// "no such table: GlobalMetadata", so its actual format was never attempted. 7 of 358 corpus units
/// failed this way.
fn has_nonempty(dir: &Path, name: &str) -> bool {
    std::fs::metadata(dir.join(name)).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn is_tdf_dir(input: &Path) -> bool {
    input.is_dir() && has_nonempty(input, "analysis.tdf")
}

/// A failed mzdata open of `input`, with any file timsrust took for `analysis.tdf` /
/// `analysis.tdf_bin` named when `input` is a TDF `.d` ([`bruker_native::name_timsrust_lookalikes`]).
fn tdf_open_error(input: &Path, e: anyhow::Error) -> anyhow::Error {
    if is_tdf_dir(input) { bruker_native::name_timsrust_lookalikes(input, e) } else { e }
}

/// Print `scan,timsrust_1overk0,sdk_1overk0,abs_diff` for every mobility scan of a TDF `.d`, so the
/// timsrust `Scan2ImConverter` calibration can be compared scan-by-scan against the vendor SDK's
/// `tims_scannum_to_oneoverk0`. Reads ONLY `analysis.tdf` (no frame/`.tdf_bin` read) so it can run on
/// a `.d` where only the metadata DB was fetched. The SDK column is blank without the SDK (e.g.
/// macOS). The optional per-frame point-count / m/z diagnostics run only if the binary is present.
fn dump_im_table(input: &Path) -> Result<()> {
    let dir = if input.is_dir() {
        input.to_path_buf()
    } else {
        input.parent().unwrap_or(input).to_path_buf()
    };
    let tdf = dir.join("analysis.tdf");

    // num_scans straight from the SQLite Frames table — no binary needed.
    let conn = vendor_sqlite::open(&tdf).with_context(|| format!("opening {}", tdf.display()))?;
    let n: i64 = conn
        .query_row("SELECT MAX(NumScans) FROM Frames", [], |r| r.get(0))
        .context("reading MAX(NumScans)")?;
    let n = n.max(0) as usize;

    let cal = bruker_native::MobilityCal::open(&tdf)?;
    let timsrust: Vec<f64> = (0..n).map(|s| cal.for_scan(s)).collect();

    #[cfg(any(windows, target_os = "linux"))]
    let sdk: Option<Vec<f64>> = match bruker_sdk::scannum_to_oneoverk0_table(&dir, 1, n) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("SDK scan→1/K0 table unavailable: {e}");
            None
        }
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let sdk: Option<Vec<f64>> = None;

    println!("scan,timsrust_1overk0,sdk_1overk0,abs_diff");
    for s in 0..n {
        match &sdk {
            Some(v) => println!(
                "{s},{:.8},{:.8},{:.3e}",
                timsrust[s],
                v[s],
                (timsrust[s] - v[s]).abs()
            ),
            None => println!("{s},{:.8},,", timsrust[s]),
        }
    }

    // Optional: per-frame point counts (needs analysis.tdf_bin). Skip silently if the binary is
    // absent/empty (the lean metadata-only mode).
    if let Ok(native) = bruker_native::NativeTofReader::open(&dir) {
        let k = 10.min(native.len());
        eprintln!("frame,timsrust_points,sdk_points,diff");
        #[cfg(any(windows, target_os = "linux"))]
        let sdk_pts: Option<Vec<usize>> = bruker_sdk::frame_point_counts(&dir, k).ok();
        #[cfg(not(any(windows, target_os = "linux")))]
        let sdk_pts: Option<Vec<usize>> = None;
        for i in 0..k {
            let t = native.frame(i).map(|f| f.tof.len()).unwrap_or(0);
            match &sdk_pts {
                Some(v) => {
                    let s = v.get(i).copied().unwrap_or(0);
                    eprintln!("{i},{t},{s},{}", t as i64 - s as i64);
                }
                None => eprintln!("{i},{t},,"),
            }
        }
    }
    Ok(())
}

/// Why the inspection report must leave the native vendor readers closed, or `None` when it may
/// open one. Only a run whose whole job is the report opens one. Under `-o` the conversion opens
/// its own: the second open ran the Agilent host over the whole run twice (2.9 GB of temp file each
/// on a 242 MB Q-TOF `.d`) and booted CoreCLR a second time for SciEX. The `--via-msconvert` lane
/// never uses the native stack, so a missing one (no `MZPC_PWIZ_DIR`, no .NET 8) must not fail it —
/// it aborted `-v --via-msconvert` on `.wiff`, `.lcd` and Waters `.raw`. Without `-o` no lane runs,
/// so `--via-msconvert` (a flag, or a `--config` profile's default) leaves the report the job: it
/// printed only a note that ProteoWizard reads the file, which nothing did.
fn native_inspect_skip(output_given: bool, via_msconvert: bool) -> Option<&'static str> {
    if !output_given {
        None
    } else if via_msconvert {
        Some("native reader not opened: --via-msconvert reads this file through ProteoWizard")
    } else {
        Some("native reader not opened for this report: the conversion opens it")
    }
}

/// Print a human report of what a reader sees (format, spectra, chromatograms) without converting —
/// the behaviour of a no-output run, and the `-v` extra during a conversion. With `skip_native` set
/// (see [`native_inspect_skip`]) no vendor library is opened: Thermo's RawFileReader, Bruker's
/// baf2sql, Agilent MHDAC, SciEX, Waters and Shimadzu. A Windows vendor reader that fails to open
/// is a `note:` line, never the run's error.
fn report_inspect(input: &Path, skip_native: Option<&str>) -> Result<()> {
    // mzPeak archive: mzdata can't open it — report members + spectrum/chromatogram counts instead.
    if filter::is_mzpeak_input(input) {
        return filter::report_inspect(input);
    }
    println!("input:         {}", input.display());
    if is_tsf_dir(input) {
        println!("format:        Bruker TSF (.d)");
        println!("spectra:       {}", bruker_tsf::TsfReader::open(input)?.len());
        return Ok(());
    }
    #[cfg(any(windows, target_os = "linux"))]
    if is_baf_dir(input) {
        println!("format:        Bruker BAF (.d)");
        match skip_native {
            Some(why) => println!("note:          {why}"),
            None => println!("spectra:       {}", bruker_baf::BafReader::open(input, None)?.len()),
        }
        return Ok(());
    }
    if is_agilent_d(input) {
        println!("format:        Agilent .d");
        #[cfg(windows)]
        {
            if is_agilent_ims_d(input) {
                println!("note:          IM-QTOF run (AcqData/IMSFrame.bin): the native lane cannot carry the drift dimension; use --via-msconvert");
            } else if let Some(why) = skip_native {
                println!("note:          {why}");
            } else {
                // Inspecting runs the host over the whole file (16 B/point in a temp file), and an
                // MRM/SIM-only run is refused by design: report either outcome, never fail the
                // inspection.
                match agilent::AgilentReader::open(input) {
                    Ok(r) => {
                        println!("spectra:       {}", r.len());
                        println!("scan types:    {}", if r.scan_types().is_empty() { "unknown" } else { r.scan_types() });
                        println!("instrument:    {}", r.device_label());
                    }
                    Err(e) => println!("note:          native reader: {e:#}"),
                }
            }
        }
        #[cfg(not(windows))]
        println!("note:          the native Agilent (MHDAC) reader runs on Windows only; use --via-msconvert here");
        return Ok(());
    }
    if is_wiff(input) {
        println!("format:        SciEX .wiff");
        #[cfg(windows)]
        {
            match skip_native {
                Some(why) => println!("note:          {why}"),
                None => match sciex::SciexReader::open(input) {
                    Ok(r) => println!("spectra:       {}", r.len()),
                    Err(e) => println!("note:          native reader: {e:#}"),
                },
            }
        }
        #[cfg(not(windows))]
        println!("note:          the native SciEX (Clearcore2) reader runs on Windows only; use --via-msconvert here");
        return Ok(());
    }
    if is_waters_raw(input) {
        println!("format:        Waters MassLynx .raw");
        #[cfg(windows)]
        {
            match skip_native {
                Some(why) => println!("note:          {why}"),
                None => match waters::WatersReader::open(input) {
                    Ok(r) => println!("spectra:       {}", r.len()),
                    Err(e) => println!("note:          native reader: {e:#}"),
                },
            }
        }
        #[cfg(not(windows))]
        println!("note:          native Waters reading needs the waters feature on Windows (or use --via-msconvert)");
        return Ok(());
    }
    if is_lcd(input) {
        println!("format:        Shimadzu LabSolutions .lcd");
        #[cfg(windows)]
        {
            match skip_native {
                Some(why) => println!("note:          {why}"),
                None => match shimadzu::ShimadzuReader::open(input) {
                    Ok(r) => println!("spectra:       {}", r.len()),
                    Err(e) => println!("note:          native reader: {e:#}"),
                },
            }
        }
        #[cfg(not(windows))]
        println!("note:          native Shimadzu reading is Windows-only (Shimadzu.LabSolutions.IO); or use --via-msconvert");
        return Ok(());
    }
    // mzdata reads a Thermo .raw through Thermo's RawFileReader, an in-process .NET runtime: a vendor
    // library like the ones above, so it stays closed beside a conversion too. The test is mzdata's
    // own, made before anything is gunzipped: a plain `.raw` name test let `x.raw.gz` through, and
    // the report decompressed it and opened RawFileReader on the copy.
    if let Some(why) = skip_native.filter(|_| mzdata_reads_thermo_raw(input)) {
        println!("format:        Thermo .raw");
        println!("note:          {why}");
        return Ok(());
    }
    let _gz = if input.is_file() { gunzip_to_temp(input)? } else { None };
    let open_path: &Path = _gz.as_ref().map(|g| g.file.as_path()).unwrap_or(input);
    if is_tdf_dir(input) {
        bruker_native::refuse_timsrust_lookalikes(input)?; // mzdata opens a TDF .d through timsrust
    }
    let mut reader = MZReaderType::<_, CentroidPeak, DeconvolutedPeak>::open_path(open_path)
        .with_context(|| format!("opening {}", input.display()))
        .map_err(|e| tdf_open_error(input, e))?;
    recover_chromatogram_index(&mut reader, input, open_path);
    println!("format:        {}", reader_format(&reader));
    println!("spectra:       {}", reader.len());
    println!("chromatograms: {}", reader.count_chromatograms());
    if is_tdf_dir(input) {
        println!("ims-compact:   on by default for TDF (pass --no-ims-compact to write f64 m/z instead)");
    }
    Ok(())
}

/// True for an Agilent `.d` (folder with an `AcqData/` subdir).
fn is_agilent_d(input: &Path) -> bool {
    input.is_dir() && input.join("AcqData").is_dir()
}

/// True for an Agilent ion-mobility (6560 IM-QTOF) `.d`: `AcqData/IMSFrame.bin` holds the drift
/// frames and is absent or empty on every non-IM instrument.
#[cfg(windows)]
fn is_agilent_ims_d(input: &Path) -> bool {
    std::fs::metadata(input.join("AcqData").join("IMSFrame.bin")).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Refine a requested chunking strategy against real m/z values: numpress-linear's floating-point
/// prediction fights a fixed-point lattice, so swap it for delta when the data is on one (exact
/// wherever a value is at most twice its predecessor, see `Cli::no_numpress`). An explicitly
/// requested delta (`--no-numpress`) is left alone. What is still numpress-linear afterwards goes
/// to the default rule, [`choose_mz_encoding`], which decides from a larger sample.
///
/// The detector itself moved to [`mz_lattice::fixed_point_lattice_scale`] (formerly the local
/// `is_fixed_point_lattice`, returning a bool) because the lattice ROUTE needs the matched scale,
/// not just the fact of a match. The decision here is unchanged: `.is_some()` is the old bool.
fn refine_chunking(
    sample_mz: &[f64],
    requested: Option<ChunkingStrategy>,
) -> Option<ChunkingStrategy> {
    match requested {
        Some(ChunkingStrategy::NumpressLinear { chunk_size })
            if mz_lattice::fixed_point_lattice_scale(sample_mz).is_some() =>
        {
            log::info!(
                "m/z is on a fixed-point lattice; using delta chunking (numpress-linear would be \
                 both larger and lossier on this data)"
            );
            Some(ChunkingStrategy::Delta { chunk_size })
        }
        other => other,
    }
}

/// The fixed-point m/z scale the CENTROID lists of these probe spectra sit on, or `None`.
///
/// Deliberately NOT `sample_mz_from` (which takes the raw arrays of every spectrum, profile
/// included): only the peaks facet is lattice-encoded, so only the values that would reach it get a
/// vote. On a centroid mzML the two coincide — the raw arrays ARE the centroids — but on a
/// profile/dual run they do not, and a profile axis (a flight-time grid) must not arm a route that
/// will never touch it.
fn probe_lattice_scale(spectra: &[mzdata::spectrum::MultiLayerSpectrum]) -> Option<f64> {
    let centroids: Vec<f64> = spectra.iter().filter_map(mz_lattice::centroid_mzs).flatten().collect();
    mz_lattice::fixed_point_lattice_scale(&centroids)
}

/// Collect m/z values from a few sample spectra, for `refine_chunking`.
fn sample_mz_from(spectra: &[mzdata::spectrum::MultiLayerSpectrum]) -> Vec<f64> {
    spectra
        .iter()
        .filter_map(|s| s.raw_arrays().and_then(|a| a.mzs().ok()).map(|v| v.to_vec()))
        .flatten()
        .collect()
}

/// True for a Shimadzu LabSolutions `.lcd` file.
fn is_lcd(input: &Path) -> bool {
    input.is_file()
        && input
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lcd"))
}

/// True for a SciEX wiff/wiff2 file.
fn is_wiff(input: &Path) -> bool {
    input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wiff") || e.eq_ignore_ascii_case("wiff2"))
}

/// `--sample N` for both msconvert lanes (mzPeak and `--to mzml`). A multi-sample WIFF is several
/// runs; with one `--outfile` msconvert writes them in turn and the LAST wins (En_PPY: 117
/// samples, one survived), so the run is picked explicitly.
fn msconvert_sample_arg(cmd: &mut Command, input: &Path) {
    if let Some(n) = sciex_sample().filter(|_| is_wiff(input)) {
        cmd.arg("--runIndexSet").arg(n.saturating_sub(1).to_string());
    }
}

/// Refuse what `msconvert_sample_arg` could not prevent: several runs written onto one output.
/// msconvert prints `writing output file: <path>` once per run, before writing it (`processFile`
/// in pwiz's `msconvert.cpp`), so more than one such line in its log means the output holds only
/// the last run. Counted from the log rather than from files: without `--outfile` pwiz names a
/// run `<wiff>-<sample name>`, and samples that share a name overwrite each other there too.
///
/// Also refused: a sample pwiz could not open. `Reader_ABI::read` catches that, prints
/// `[Reader_ABI::read] Error opening run <i> in <file>` and goes on with the rest, so the runs it
/// hands msconvert are a subset, numbered without the gap — `--runIndexSet` then selects a
/// different sample than `--sample` names, and a two-sample file with one unreadable is one run.
fn refuse_multi_run(log: &Path) -> Result<()> {
    // ponytail: read once msconvert has written EVERY run (En_PPY: all 117); tail the log while it
    // runs and kill it at the second line if that wait matters.
    let log = String::from_utf8_lossy(&fs::read(log).unwrap_or_default()).into_owned();
    let unopened: Vec<&str> = log.lines().filter(|l| l.contains("Error opening run")).collect();
    if !unopened.is_empty() {
        bail!(
            "msconvert could not open {} of the input's runs and skipped them, so the output would \
             hold a subset, and --sample would count only the runs it could open:\n{}",
            unopened.len(),
            unopened.join("\n")
        );
    }
    let runs = log.matches("writing output file:").count();
    if runs > 1 {
        bail!(
            "msconvert wrote {runs} runs onto the one output, so only the last survived; an output \
             is ONE run — pass --sample <1..{runs}> to choose which to convert"
        );
    }
    Ok(())
}

/// True for a Waters MassLynx `.raw`. Unlike a Thermo `.raw` (a single FILE), a Waters `.raw` is
/// a DIRECTORY with a `.raw` extension that holds `_HEADER.TXT` and per-function `_FUNCnnn.DAT`
/// files. Requiring `is_dir()` keeps it from colliding with the Thermo `.raw` file; the
/// `_HEADER.TXT` / `_FUNC*.DAT` marker keeps it from colliding with Bruker/Agilent `.d` dirs.
fn is_waters_raw(input: &Path) -> bool {
    if !input.is_dir() {
        return false;
    }
    let is_dot_raw = input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("raw"));
    if !is_dot_raw {
        return false;
    }
    if input.join("_HEADER.TXT").exists() {
        return true;
    }
    // Otherwise accept any `_FUNC*.DAT` (case-insensitive) inside the directory.
    let Ok(entries) = std::fs::read_dir(input) else {
        return false;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("_FUNC") && upper.ends_with(".DAT") {
                return true;
            }
        }
    }
    false
}

/// Reject inputs that have no native reader on THIS platform, with actionable guidance. The native
/// vendor readers are compiled in where the vendor libraries exist (Agilent/SciEX: Windows; Bruker
/// BAF: Windows + Linux); elsewhere the `--via-msconvert` lane is the path.
fn guard_unsupported_vendor(input: &Path) -> Result<()> {
    #[cfg(not(windows))]
    if is_agilent_d(input) {
        return Err(UnsupportedVendor(
            "Agilent .d native reading is available only on Windows (MHDAC vendor SDK). \
             On this platform use `--via-msconvert`."
                .to_string(),
        )
        .into());
    }
    #[cfg(not(windows))]
    if is_wiff(input) {
        return Err(UnsupportedVendor(
            "SciEX .wiff native reading is available only on Windows (Clearcore2 vendor SDK). \
             On this platform use `--via-msconvert`."
                .to_string(),
        )
        .into());
    }
    #[cfg(not(windows))]
    if is_lcd(input) {
        return Err(UnsupportedVendor(
            "Shimadzu .lcd native reading is available only on Windows (Shimadzu.LabSolutions.IO \
             vendor DLL). On this platform use `--via-msconvert`."
                .to_string(),
        )
        .into());
    }
    #[cfg(not(windows))]
    if is_waters_raw(input) {
        return Err(UnsupportedVendor(
            "Waters MassLynx .raw native reading is available only on Windows (MassLynx vendor SDK). \
             On this platform use `--via-msconvert`."
                .to_string(),
        )
        .into());
    }
    // Bruker BAF has a native reader on Windows + Linux but not macOS.
    #[cfg(not(any(windows, target_os = "linux")))]
    if input.is_dir() && input.join("analysis.baf").exists() {
        return Err(UnsupportedVendor(
            "Bruker BAF .d native reading is available only on Windows/Linux (libbaf2sql_c). \
             On this platform use `--via-msconvert`."
                .to_string(),
        )
        .into());
    }
    let _ = input;
    Ok(())
}

/// **The one `msconvert` invocation.** Resolve the executable (`--msconvert-path`, else
/// `$MSCONVERT_PATH`, else `msconvert` on PATH), run it into a fresh directory under `outdir` with
/// its stdout+stderr captured, and hand back the guard owning that directory and the mzML inside it.
///
/// Both lanes that shell out to ProteoWizard — `--via-msconvert` (→ mzPeak) and
/// `--via-msconvert --to mzml` — ran their own copy of these twelve steps, identical down to both
/// `bail!` strings, and differing only in where the temporary directory goes and in how helpful the
/// "not found" message was. `outdir` is now the one real difference: the `--to mzml` lane passes the
/// output's own directory so the rename cannot cross a volume, the mzPeak lane passes the system
/// temp dir because it only reads the file in place.
///
/// `--ignoreUnknownInstrumentError` is passed unconditionally: newer SCIEX instruments (ZenoTOF
/// 7600, newer TripleTOF) report a model string ProteoWizard's hand-curated `Reader_ABI` map does
/// not know, and without the flag the reader THROWS and writes no mzML — msconvert itself recommends
/// exactly this flag, and it is benign on recognised instruments. The captured log is what makes a
/// failure self-diagnosing (unknown instrument / unsupported format / missing sidecar) instead of a
/// bare exit code, and it is also what [`refuse_multi_run`] reads to catch a multi-run input.
fn run_msconvert(input: &Path, outdir: &Path, msconvert_path: Option<&Path>) -> Result<TranscodeGuard> {
    let exe: std::ffi::OsString = msconvert_path
        .map(|p| p.as_os_str().to_os_string())
        .or_else(|| std::env::var_os("MSCONVERT_PATH"))
        .unwrap_or_else(|| "msconvert".into());
    // The intermediate mzML goes to a temp dir the guard removes on every return; "msconvert not
    // found" used to return through `?` below and leave it behind.
    let tmp = msconvert_dir(outdir)?;
    let log_path = tmp.dir.join("msconvert.log");
    let mut cmd = Command::new(&exe);
    cmd.arg(input)
        .arg("--mzML")
        .arg("--ignoreUnknownInstrumentError")
        .arg("--outdir")
        .arg(&tmp.dir)
        .arg("--outfile")
        .arg("via_msconvert.mzML");
    msconvert_sample_arg(&mut cmd, input);
    if let Ok(f) = fs::File::create(&log_path) {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(std::process::Stdio::from(f)).stderr(std::process::Stdio::from(f2));
        }
    }
    let status = cmd.status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!(
                "msconvert not found ({}). Install ProteoWizard and put msconvert on PATH, or pass \
                 --msconvert-path / set $MSCONVERT_PATH. (Windows, or Wine.)",
                exe.to_string_lossy()
            )
        } else {
            anyhow!("running msconvert: {e}")
        }
    })?;
    let tail = || -> String {
        fs::read_to_string(&log_path)
            .ok()
            .map(|s| {
                let lines: Vec<&str> = s.lines().collect();
                lines[lines.len().saturating_sub(15)..].join("\n")
            })
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("\n--- msconvert output (tail) ---\n{s}"))
            .unwrap_or_default()
    };
    if !status.success() {
        bail!("msconvert failed (exit {:?}){}", status.code(), tail());
    }
    if !tmp.file.exists() {
        bail!("msconvert reported success but produced no mzML at {}{}", tmp.file.display(), tail());
    }
    refuse_multi_run(&log_path)?;
    Ok(tmp)
}

/// Interim cross-vendor lane (PLAN §3.7): run ProteoWizard `msconvert` to produce an mzML, then
/// convert that mzML to mzPeak through the existing path. Reuses everything downstream of the reader,
/// `--image` / `--sdrf` included (they used to be hard-coded away here, so the same command kept or
/// lost its SDRF depending on whether a native reader existed). `vendor` is passed through for
/// uniformity but has nothing to act on: `embed_vendor_members` keys on the READ path, which is the
/// temp mzML, so no side-file of the original input is embedded — `run` refuses `--aux` on this lane
/// for that reason.
#[allow(clippy::too_many_arguments)]
fn convert_via_msconvert(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    msconvert_path: Option<&Path>,
    synth_chroms: bool,
    tof_grid: Option<TofGridMode>,
    vendor: Option<&vendor::VendorPolicy>,
    images: &[PathBuf],
    sdrf: Option<&Path>,
) -> Result<()> {
    let tmp = run_msconvert(input, &std::env::temp_dir(), msconvert_path)?;
    let mzml = &tmp.file;

    // msconvert produces SCIEX/Agilent mzML; the (detected, bounded-lossy) TOF-grid is opt-in and
    // OFF by default — pass the caller's mode through (this is the mzML path strategy A applies to).
    convert_file(mzml, output, chunk, zstd_level, vendor, synth_chroms, tof_grid, images, sdrf, true, None)
}

/// The `--to mzml` lane: convert `input` to a plain **mzML** via the mzdata writer, streaming the
/// read spectra straight through — no mzPeak encoders (ims-compact / TOF-grid / chunking /
/// byte-plane / side-file embedding all bypassed). Covers every format the tool reads: the
/// Windows-native vendor readers (SciEX/Waters/Agilent/Shimadzu, Bruker TSF/BAF) plus everything
/// mzdata reads directly (mzML/imzML, Thermo `.raw`, Bruker TDF). `--via-msconvert` has msconvert
/// write the mzML instead.
fn convert_to_mzml(
    input: &Path,
    output: &Path,
    via_msconvert: bool,
    msconvert_path: Option<&Path>,
) -> Result<()> {
    if via_msconvert {
        return msconvert_to_mzml(input, output, msconvert_path);
    }
    // Native-only vendor formats (mzdata can't read these) → native reader → mzML.
    if is_tsf_dir(input) {
        let r = bruker_tsf::TsfReader::open(input)?;
        return write_native_mzml(input, output, r.len(), |i| r.spectrum(i));
    }
    #[cfg(any(windows, target_os = "linux"))]
    if is_baf_dir(input) {
        let r = bruker_baf::BafReader::open(input, None)?;
        return write_native_mzml(input, output, r.len(), |i| r.spectrum(i));
    }
    #[cfg(windows)]
    if is_wiff(input) {
        let r = sciex::SciexReader::open_run(input, sciex_sample())?;
        write_native_mzml(input, output, r.len(), |i| r.spectrum(i))?;
        // mzML has no `transformations` list to declare the glue's value changes in: say them.
        if let Some(msg) = r.take_value_changes().warning() {
            log::warn!("{msg}; mzML has no transformations list to declare them in");
        }
        return Ok(());
    }
    #[cfg(windows)]
    if is_waters_raw(input) {
        let r = waters::WatersReader::open(input)?;
        // An imaging run with a grid: the reader puts each scan's pixel on it (`IMS:1000050/51`),
        // so the export states the grid those are indices of and declares the vocabulary.
        let grid = r.imaging().and_then(|im| im.scan_settings());
        return write_native_mzml_with(input, output, r.len(), grid, |i| r.spectrum(i));
    }
    #[cfg(windows)]
    if is_agilent_d(input) {
        if is_agilent_ims_d(input) {
            bail!(
                "{} is an Agilent IM-QTOF run (AcqData/IMSFrame.bin present): the native lane cannot \
                 carry its drift dimension; export this run with --via-msconvert",
                input.display()
            );
        }
        let r = agilent::AgilentReader::open(input)?;
        return write_native_mzml(input, output, r.len(), |i| r.spectrum(i));
    }
    #[cfg(windows)]
    if is_lcd(input) {
        // Honour --representation here too. mzML carries ONE representation per spectrum, so the
        // default `both` still has to collapse to one on export; but an explicit `profile` /
        // `centroid` must pick which, and previously did not reach this path at all -- the two
        // exports came out byte-identical.
        // mzML holds ONE representation per spectrum. Under the faithful `both` default the reader
        // hands the writer profile arrays PLUS a centroid peak list, and mzdata then serialises the
        // typed peaks while taking continuity from the description -- writing centroid data labelled
        // `profile spectrum`. Collapse here instead, to the profile (less-processed) view, so the
        // bytes and the label agree. `Representation::Profile` already falls back to whatever the
        // file actually stores, so a centroid-only `.lcd` still exports correctly-labelled centroids.
        let rep = match representation() {
            RepresentationArg::Both => {
                log::info!(
                    "--to mzml: mzML carries one representation per spectrum; exporting the profile \
                     view where present (pass --representation centroid for the peak lists)"
                );
                shimadzu::Representation::Profile
            }
            RepresentationArg::Profile => shimadzu::Representation::Profile,
            RepresentationArg::Centroid => shimadzu::Representation::Centroid,
        };
        let r = shimadzu::ShimadzuReader::open_with(input, rep)?.with_other_levels(shimadzu::Representation::Profile);
        return write_native_mzml(input, output, r.len(), |i| r.spectrum(i));
    }
    // Agilent profile `.d` off Windows: the pure-Rust MSProfile.bin reader gives native mzML without
    // msconvert (same reader the mzPeak grid lane uses). Must run BEFORE guard_unsupported_vendor,
    // which rejects Agilent `.d`. If the reader can't open this `.d` (e.g. an ion-mobility / flat
    // MSScan.xsd variant it doesn't model), fall through to the typed "use --via-msconvert" guidance
    // rather than surfacing a raw schema-parse error.
    #[cfg(not(windows))]
    if is_agilent_d(input) && agilent_profile::has_profile(input) {
        match agilent_profile::AgilentProfileReader::open(input) {
            Ok(reader) => return write_agilent_profile_mzml(reader, input, output),
            Err(e) => log::warn!(
                "native Agilent profile→mzML unavailable for {}: {e:#}",
                input.display()
            ),
        }
    }
    // Off-Windows: the native-only vendor formats can't be read here (typed unsupported error).
    guard_unsupported_vendor(input)?;

    // mzdata-readable (mzML/imzML, Thermo `.raw`, Bruker TDF). The Latin-1 transcode +
    // empty-param-group sanitize are XML-FILE-only workarounds — applying them to a directory
    // vendor unit (a `.d`) would `read()` the directory fd and fail EISDIR before we ever reach the
    // reader, so gate them on a file input.
    let (_gz, _utf8, _sanitized, _typed, read_path): (
        Option<GunzipGuard>,
        Option<TranscodeGuard>,
        Option<SanitizedTemp>,
        Option<TranscodeGuard>,
        PathBuf,
    ) = if input.is_file() {
            let gz = gunzip_to_temp(input)?;
            let plain: &Path = gz.as_ref().map(|g| g.file.as_path()).unwrap_or(input);
            let utf8 = transcode_to_utf8(plain)?;
            let utf8_path: &Path = utf8.as_ref().map(|g| g.file.as_path()).unwrap_or(plain);
            let sanitized = sanitize_param_groups(utf8_path)?.map(SanitizedTemp);
            let rp = sanitized.as_ref().map(|s| s.0.clone()).unwrap_or_else(|| utf8_path.to_path_buf());
            // mzML has no transformations list: the warning is the declaration.
            let typed = replace_obsolete_integer_terms(&rp, "")?;
            let rp = typed.as_ref().map(|g| g.file.clone()).unwrap_or(rp);
            (gz, utf8, sanitized, typed, rp)
        } else {
            (None, None, None, None, input.to_path_buf())
        };
    let literal_cv = preserve_literal_mzml_cv(&read_path)?;
    let read_path = literal_cv.as_ref().map(|copy| copy.file.clone()).unwrap_or(read_path);
    if is_tdf_dir(input) {
        bruker_native::refuse_timsrust_lookalikes(input)?; // mzdata opens a TDF .d through timsrust
    }
    let mut reader = MZReaderType::<_, CentroidPeak, DeconvolutedPeak>::open_path(&read_path)
        .with_context(|| format!("opening {}", input.display()))
        .map_err(|e| tdf_open_error(input, e))?;
    recover_chromatogram_index(&mut reader, input, &read_path);
    // A TDF with a ModelType-2 m/z calibration is read on timsrust's chord, as the archive lanes
    // read it since 0.14.0 (`convert_file`); through 0.16.0 this lane kept mzdata's ModelType-1
    // reading of the row and wrote every m/z an order of magnitude low (SBA415: 21.03 for 270.18).
    mzdata_tdf_needs_chord(&mut reader, input, "mzML has no transformations list to declare it in");

    use mzdata::prelude::{MSDataFileMetadata, SpectrumSource};
    // mzdata reaches chromatograms only by offset, through the index `recover_chromatogram_index`
    // checked, so where the spectrum pass leaves the reader does not matter.
    let source_chroms: Vec<Chromatogram> = chromatograms_by_index(&mut reader, &read_path).collect();
    warn_unread_chromatograms(input, &read_path, source_chroms.len());
    let _ = reader.reset();
    // The mzPeak lane's rule for Thermo windows without a stated width (`thermo_isolation`). mzML
    // has no transformations list, so the run's warning is the only declaration here.
    let mut thermo_windows = matches!(reader, MZReaderType::ThermoRaw(_))
        .then(|| thermo_isolation::UnstatedWidthGuard::open(&read_path));
    // A TDF gets the `--no-ims-compact` archive lane's mobility remap (`convert_file`). Through
    // 0.16.0 this lane wrote mzdata's params as they come: every diaPASEF MS2 spectrum's
    // `ion mobility lower limit` ABOVE its `upper limit` (1.3674 / 1.1931), which OpenSWATH's strict
    // `lower < IM < upper` precursor test then matched against nothing, and on timsrust's linear
    // map while the spectrum's mobility array is on mzdata's ModelType-2 calibration. Always on
    // that model here, whatever `--no-tims-recalibration` says (inert on this lane): the arrays
    // cannot leave it, and the limits must bracket them.
    let tdf_remap = if matches!(reader, MZReaderType::BrukerTDF(_)) {
        match bruker_native::TdfMobilityRemap::open_with(input, true) {
            Ok(r) => Some(r),
            Err(e) => {
                log::warn!(
                    "TDF mobility remap unavailable ({e:#}); the window-limit 1/K0 params stay as \
                     mzdata's reader writes them (inverted, on timsrust's linear approximation) and \
                     the isolation-window band is not written"
                );
                None
            }
        }
    } else {
        None
    };

    // Guard before writer: `w` is dropped first (the handle closes), then the guard removes the tmp.
    // Sibling mzML prologues — change one, look at the other three: `convert_to_mzml`,
    // `filter_mzpeak_to_mzml`, `write_native_mzml`, `write_agilent_profile_mzml`. They are NOT one
    // helper on purpose: the four differ in whether they copy the reader's metadata, whether they
    // open the spectrumList here, and whether the count is exact or an upper bound, so a shared
    // prologue would take more parameters than the copies have lines. The EPILOGUE is shared
    // ([`finish_mzml`]), because there the four were identical.
    let tmp = mzml_tmp_path(output);
    let tmp_guard = TmpGuard::new(&tmp);
    // An mzML or imzML source: everything this lane reads from the source's own text beside what
    // mzdata hands over, in ONE streamed pass over its bytes ([`mzml_unstated::SourceText`]) —
    // which spectra and chromatograms state a zero of the four terms mzdata's model holds as plain
    // numbers (`stated`, below), each spectrum's `sourceFileRef` (`source_refs`, below) and whether
    // an imaging term is mentioned (`ims`). Through 0.17.0-rc.2 these were three passes over the
    // text, 0.04–0.21 s of every export of a 40–180 MB mzML (the audit of 2026-10-01).
    let scan_lane = matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_));
    let mut text = scan_lane.then(|| mzml_unstated::SourceText::read(&read_path, ["IMS:1"])).transpose().unwrap_or_else(|e| {
        log::warn!(
            "{}: its text was not read ({e}): the IMS vocabulary is not declared, no spectrum's sourceFileRef is kept, and \
             every `scan start time`, `ion injection time`, `peak intensity` and `collision energy` of 0 is written, stated \
             by the source or not",
            input.display()
        );
        None
    });
    // Imaging terms need their vocabulary in the cvList, which mzdata's writer fills with MS and UO
    // alone: an imzML always states some; an mzML is searched for one (pixel positions on its
    // scans, a grid in its scan settings). Through 0.16.0 every `cvRef="IMS"` of an export named a
    // vocabulary the document did not declare.
    let ims = match &reader {
        MZReaderType::IMzML(_) => true,
        MZReaderType::MzML(_) => text.as_ref().is_some_and(|t| t.mentions[0]),
        _ => false,
    };
    // imzML: the header's file content (storage mode, UUID, checksum), read once for the UUID check
    // here and the provenance params below. An `.ibd` that begins with another UUID than the
    // header states is not this imzML's: refused before the output exists unless `--force`, as the
    // archive lane refuses it (owner decision D7); forced, the warning is the declaration — mzML
    // has no transformations list.
    let imzml_content: Option<Vec<imaging::RawParam>> = matches!(reader, MZReaderType::IMzML(_)).then(|| {
        imaging::read_file_content(&read_path).unwrap_or_else(|e| {
            log::warn!("imzML file provenance not read: {e:#}");
            Vec::new()
        })
    });
    if let Some(content) = &imzml_content {
        if let Some(ibd) = imaging::ibd_beside(input).or_else(|| imaging::ibd_beside(&read_path)) {
            match imaging::ibd_uuid(&ibd) {
                Ok(found) => {
                    if let Some((stated, found)) = imaging::uuid_mismatch(content, &found) {
                        if !force() {
                            return Err(ibd_uuid_mismatch_error(&ibd, stated, found));
                        }
                        log::warn!(
                            "{}: the .ibd begins with {}, the imzML states {stated}: they are not the pair the imzML \
                             describes; exported under --force, the stated value kept (mzML has no transformations list to declare it in)",
                            ibd.display(),
                            imaging::found_uuid_text(found)
                        );
                    }
                }
                Err(e) => log::warn!("the .ibd UUID was not checked: {e:#}"),
            }
        }
    }
    let contacts: Vec<String> = header_contacts(input, &read_path, scan_lane).iter().map(mzml_contact::Contact::xml).collect();
    let run = mzml_header::RunCell::default();
    let source_cvs = scan_lane.then(|| mzml_refs::Header::read(&read_path).ok()).flatten().into_iter()
        .flat_map(mzml_refs::Header::extra_vocabularies)
        .map(mzml_header::Cv::from);
    let mut w = mzdata::io::mzml::MzMLWriter::new(mzml_sink(&tmp, ims.then(mzml_header::Cv::ims).into_iter().chain(source_cvs), &run, contacts)?);
    w.copy_metadata_from(&reader);
    // The source's scan settings (an imaging run's grid and pixel size, an inclusion list): the
    // writer holds the list, but its metadata trait does not reach it, so `copy_metadata_from`
    // left it empty and no export had a `<scanSettingsList>`.
    w.scan_settings = reader.scan_settings().cloned().unwrap_or_default();
    // An mzML or imzML source: the archive lane's check of the references the source states between
    // its own lists ([`mzml_refs`]) — the entries mzdata skips for being self-closing put back, a
    // reference that names nothing dropped, one warning — and with it what else that lane reads
    // back from the header: the source files' checksums as the text stated (mzdata reads a digest
    // of digits as a number) and each spectrum's `sourceFileRef` (read above). The ids are decoded
    // for it as that lane decodes them and written escaped again ([`encode_xml_ids`]). Through
    // 0.17.0-rc.1 this lane copied each reference as mzdata read it: a scan naming a configuration
    // the source does not state was written naming one the export did not declare either.
    let mut source_refs = scan_lane.then(|| {
        decode_pwiz_ids(&mut w);
        let spectrum_files = text.as_mut().map(|t| std::mem::take(&mut t.spectrum_files)).unwrap_or_default();
        let mut refs = mzml_refs::DanglingRefs::check_with_spectrum_files(&read_path, &mut w, spectrum_files);
        refs.number_scans_ahead(&mut w);
        refs
    });
    // mzdata keeps a `startTimeStamp` only when it is RFC 3339 with an offset; the header has it as
    // written, and it is read as the archive lane reads it ([`mzml_start_time`]).
    let wall_clock = mzml_start_clock(&mut w, source_refs.as_ref().and_then(|r| r.start_time_stamp()), reader_format(&reader));
    // imzML: the file provenance mzdata consumes (storage mode, UUID, `.ibd` checksum), put back
    // as the archive lane does, and that lane's rules for the scan settings, so the direct export
    // and the export of the archive state the same.
    if let Some(content) = &imzml_content {
        w.file_description_mut().contents.extend(imaging::provenance_params(content));
        imzml_scan_settings_for_mzml(input, &read_path, &mut w.scan_settings);
    }
    prepare_mzml_header(&mut w, input, wall_clock, &run);
    let mut configurations = MzmlScanConfigurations::of(&w);
    let cap = max_spectra();
    let n_spec = cap.map_or_else(|| reader.len(), |m| m.min(reader.len()));
    w.set_spectrum_count(n_spec as u64);
    // Open the spectrumList NOW so chromatograms (written after it) have a valid state even when the
    // input has zero spectra (a chromatogram-only SRM/MRM file) — otherwise `write_chromatogram`
    // fails to transition into the chromatogramList.
    w.start_spectrum_list().map_err(|e| anyhow!("opening mzML spectrumList: {e}"))?;

    // A TDF: the points handed over per frame against `Frames.NumPeaks`, as the `--no-ims-compact`
    // archive lane counts them (`convert_file`), with the lane's point count per spectrum.
    let mut tdf_points = tdf_frame_points(&reader, input);
    let mut points = fidelity::SourceTally::new(false);
    let mut ran_out = true;
    // The zeros the source states in its own text, which stay; every other 0 of those terms is
    // mzdata's default for "not stated" and is not written ([`mzml_unstated`]). Only an mzML or
    // imzML can state one, or leave a scan without a time: a vendor reader gives every scan its
    // time and has no way to say "measured, and 0" of the others. A source whose text could not be
    // read (warned about above) keeps every 0.
    let stated = match (scan_lane, text.take()) {
        (true, Some(text)) => text.zeros,
        (true, None) => mzml_unstated::StatedZeros::everything(),
        (false, _) => Default::default(),
    };
    if stated.count() > 0 {
        log::info!(
            "{} spectra and chromatograms state a zero start time, injection time, selected-ion intensity or collision \
             energy themselves: kept",
            stated.count()
        );
    }
    let stated_by = |id: &str| if scan_lane { stated.spectrum(id) } else { mzml_unstated::Zeros::TIME };
    let mut written = 0usize;
    // imzML spectra typed MS1 at `ms level` 0, written at level 1 as the archive lane writes them
    // (owner decision D6, `imaging::ms_level_zero_as_one`); mzML has no transformations list, so
    // the warning after the loop is the declaration.
    let mut ms_level_raised = 0usize;
    for (i, mut spec) in reader.iter().enumerate() {
        if cap.is_some_and(|m| i >= m) {
            if let Some(a) = tdf_points.as_mut() {
                a.finish(Some(spec.id()));
            }
            ran_out = false;
            break;
        }
        if let Some(a) = tdf_points.as_mut() {
            a.observe(spec.id(), points.observe_points(&spec));
        }
        if imzml_content.is_some() && imaging::ms_level_zero_as_one(spec.description_mut()) {
            ms_level_raised += 1;
        }
        // mzdata's mzML writer panics on an array without a data type (`require_typed_arrays`).
        if scan_lane {
            require_typed_arrays(&spec)?;
            // The arrays the source holds, not the peak list mzdata builds from a centroid
            // spectrum's: that list is m/z (64-bit) and intensity (32-bit) and nothing else, so
            // through 0.17.0-rc.1 this lane dropped every other array of a centroid spectrum — the
            // `mean inverse reduced ion mobility array` of all 15 spectra of ProteoWizard's
            // `Hela_QC_PASEF_Slot1-first-6-frames-combineIMS-centroid.mzML` — and narrowed a 64-bit
            // intensity array to 32 bits, without a word. The archive lane exports the arrays
            // ([`with_peak_facet_arrays`]); `--lossless` stores them the same way.
            spec = without_peak_sets(spec);
        }
        if let Some(r) = source_refs.as_mut() {
            r.check_spectrum(spec.description_mut());
            // This lane writes the source's arrays, and with them the processing each one names.
            if let Some(arrays) = spec.arrays.as_mut() {
                r.check_arrays(arrays);
            }
        }
        configurations.apply(spec.description_mut());
        encode_source_file_ref(spec.description_mut());
        if let Some(g) = thermo_windows.as_mut() {
            g.apply(spec.description_mut());
        }
        if let Some(r) = &tdf_remap {
            tdf_mzml_description(r, spec.description_mut());
        }
        // By the type's axis, not `!is_mass_spectrum()`: mzdata tests a type's direct parents only,
        // so MS:1000789 and MS:1000790, which ARE mass spectra, would count as something else.
        let zeros = stated_by(spec.id());
        if spec.spectrum_type().is_some_and(|t| t.default_main_axis() == ArrayType::WavelengthArray) {
            mzml_unstated::mark_start_times(spec.description_mut(), zeros);
            write_wavelength_spectrum(&mut w, &mut spec)?;
        } else {
            write_mzml_spectrum(&mut w, &mut spec, zeros).map_err(|e| anyhow!("writing spectrum {i} to mzML: {e}"))?;
        }
        written += 1;
    }
    if let (true, Some(a)) = (ran_out, tdf_points.as_mut()) {
        a.finish(None);
    }
    // The archive lane declares this as `bruker:out-of-window-points-dropped`; an mzML has no
    // transformations list, and its header was written before the first frame was read.
    if let Some(msg) = tdf_points.as_ref().and_then(bruker_native::FramePointAccount::warning) {
        log::warn!("{msg}; mzML has no transformations list to declare {} in", bruker_native::OUT_OF_WINDOW_DROPPED);
    }
    if let Some(g) = &thermo_windows {
        g.report();
    }
    if ms_level_raised > 0 {
        log::warn!(
            "{ms_level_raised} spectra typed MS1 spectrum (MS:1000579) state ms level 0; written with ms level 1 (mzML has \
             no transformations list to declare {} in)",
            imaging::MS_LEVEL_0_AS_1
        );
    }
    configurations.report();
    // Same truncated-source cross-check the mzPeak lanes make; the `?` drops the writer and then
    // the guard, so a truncated source leaves no half mzML that looks like a successful conversion.
    assert_source_complete(input, written, cap)?;
    // Pass through the source's chromatograms (SRM/SIM/vendor traces — otherwise silently lost,
    // fatal for MRM data), its own TIC/base-peak included; the writer's spectrum-derived summary is
    // added only for the kind the source lacks. A Bruker TDF `.d` adds its HyStar device traces, as
    // its archive does ([`bruker_traces`]).
    let traces = if input.is_dir() { bruker_traces::read(input) } else { Vec::new() };
    let source_chroms: Vec<Chromatogram> = source_chroms
        .into_iter()
        .map(|mut c| {
            let zeros = stated.chromatogram(c.id());
            mzml_unstated::mark_precursors(c.description_mut().precursor.iter_mut(), zeros);
            if let Some(r) = source_refs.as_mut() {
                r.check_arrays(&mut c.arrays);
            }
            c
        })
        .collect();
    // After the chromatograms' arrays were checked too.
    if let Some(r) = &source_refs {
        r.warn_mzml(input, "source");
    }
    write_source_chromatograms_mzml(&mut w, source_chroms.into_iter().chain(traces.into_iter().map(|t| t.chromatogram)))?;

    finish_mzml(w, tmp_guard, output)
}

/// The archive lane's rules for an imzML's scan settings ([`convert_file`]: the pixel-size rule,
/// a unit accession its name contradicts, the obsolete "one way"), on the list the direct mzML
/// export is about to write, so both exports of one imzML state the same grid. Handed over as
/// mzdata reads them they did not: mzdata resolves a unit by its NAME, so a pixel size stated in
/// `UO:0000015` (centimetre) named "micrometer" was exported as a clean 50 µm without a word, where
/// the archive lane warns and, when the value cannot be tested, drops it. An mzML has no
/// transformations list: the warnings are the declaration.
fn imzml_scan_settings_for_mzml(input: &Path, read_path: &Path, list: &mut [mzdata::meta::ScanSettings]) {
    let mut fixes = imaging::read_scan_settings(read_path).map(|s| imaging::pixel_size_fixes(&s)).unwrap_or_else(|e| {
        log::warn!("imzML pixel-size check skipped: {e:#}");
        Vec::new()
    });
    let mut applied: Vec<&'static str> = Vec::new();
    for settings in list.iter_mut() {
        if let Some(f) = fixes.iter_mut().find(|f| f.settings_id == settings.id) {
            imaging::apply(f, settings);
            if imaging::check_written_units(f, settings) {
                applied.push(imaging::UNIT_FROM_NAME);
            }
        }
        if imaging::one_way_to_flyback(settings) {
            applied.push(imaging::ONE_WAY_AS_FLYBACK);
        }
    }
    for f in &fixes {
        for m in f.unit_mismatches.iter().chain(&f.written_units).chain(&f.extent_mismatches) {
            log::warn!("imzML scan settings {}: {m}", f.settings_id);
        }
        if !f.transformations.is_empty() {
            log::warn!("imzML scan settings {}: pixel size — {} ({})", f.settings_id, f.case, f.detail);
            applied.extend(f.transformations.iter().copied());
        }
    }
    if !applied.is_empty() {
        log::warn!(
            "{}: scan settings are written as the archive lane writes them ({}); mzML has no transformations list to declare that in",
            input.display(),
            applied.join(", ")
        );
    }
}

/// The mzPeak-INPUT filter path with an mzML output. Reads the `.mzpeak` with the sync `MzPeakReader`
/// — which decodes every buffer transform (delta chains, numpress, and the timsTOF `SqrtMzFromTof`
/// tof→m/z), so iterated spectra carry real m/z, not raw tof, and (from the peak facet's arrays,
/// [`with_peak_facet_arrays`]) ion mobility — keeps the spectra
/// passing the RT / MS-level predicate, and writes them to a real mzML via the mzdata writer. This is
/// the "slice a mzPeak to a narrow RT window, then hand the small mzML to a search engine
/// (Sage/MSFragger)" workflow. Aux/vendor embedding does not apply to an mzML output and is
/// silently ignored.
///
/// The survivors are `filter.rs`'s: `spectrum.time` (stored in **minutes**) ∈ `--rt` AND
/// `ms_level` ∈ the `--ms-level` set, read from `spectra_metadata` by [`filter::surviving_spectra`].
/// `--rt` cuts the archive's chromatograms to the same window ([`cut_chromatogram_to_window`]), as
/// rewriting the archive first and exporting that does; the direct export wrote them whole.
fn filter_mzpeak_to_mzml(input: &Path, output: &Path, opts: &filter::FilterOpts) -> Result<()> {
    use mzdata::prelude::{MSDataFileMetadata, SpectrumLike, SpectrumSource};
    use mzpeak_prototyping::MzPeakReader;

    let filtering = opts.rt.is_some() || !opts.ms_levels.is_empty();

    let mut reader =
        MzPeakReader::new(input).with_context(|| format!("opening {} as mzPeak", input.display()))?;
    reject_legacy_tof_delta(input, reader.file_index().metadata.get("ims_calibration"))?;
    let total = reader.len();
    // An mzPeak spectrum may carry BOTH facets; an mzML spectrum cannot. The reader's default
    // preference is profile, so the peak lists are dropped — correct, but it used to be silent.
    // Say so, once, with the count, rather than quietly halving what the archive holds.
    {
        let dp = reader.metadata.spectra.data_point_counts();
        let pk = reader.metadata.spectra.peak_counts();
        let dual = dp
            .iter()
            .zip(pk.iter())
            .filter(|(d, p)| **d > 0 && **p > 0)
            .count();
        if dual > 0 {
            log::warn!(
                "{dual}/{total} spectra carry both a profile and a peak facet; mzML holds one \
                 representation per spectrum, so the profile view is exported and the peak lists \
                 are dropped"
            );
        }
    }
    let cap = max_spectra();

    // The surviving indices, known up front for the spectrumList `count` attribute: the indices the
    // archive holds, ascending, up to MZPC_MAX_SPECTRA of them (not `0..total`: an archive an older
    // rewrite filtered with --rt or --ms-level keeps each survivor's original index, and counting up
    // from 0 asked for spectra that were filtered out while never reaching the last ones), and of
    // those, when something filters, the ones one scan of the `time` / `ms_level` columns keeps. This
    // was a metadata-only read of every spectrum, filtered or not, before the survivors were read
    // again in full: 265 s for the 32,700 spectra of MSV000099123's `…_8225.mzpeak` before a first
    // write.
    let mut indices: Vec<usize> = reader.get_index().iter().map(|(_, i)| *i as usize).collect();
    indices.sort_unstable();
    // The wavelength (UV/PDA) spectra live in facets of their own, which this export never read: a
    // PDA run's archive came out without its 8 (Waters) or 520 (Agilent) UV spectra, and no warning.
    let wavelength = exported_wavelength_spectra(&reader, opts)?;
    let wavelength_time: std::collections::HashMap<u64, Option<f64>> = wavelength.iter().copied().collect();
    let mut items: Vec<ExportItem> = if wavelength.is_empty() {
        indices.iter().map(|&i| ExportItem::Mass(i)).collect()
    } else {
        let times: std::collections::HashMap<u64, Option<f64>> =
            filter::metadata_index_times(&reader, false)?.unwrap_or_default().into_iter().collect();
        let mass: Vec<(usize, Option<f64>)> = indices.iter().map(|&i| (i, times.get(&(i as u64)).copied().flatten())).collect();
        interleave_by_time(&mass, &wavelength)
    };
    // MZPC_MAX_SPECTRA takes the archive's first spectra, then the filters apply, as they did when only
    // mass spectra were exported; a wavelength spectrum counts toward it, as in every import lane.
    items.truncate(cap.unwrap_or(usize::MAX));
    if filtering {
        let kept = filter::surviving_spectra(&reader, opts)?.kept;
        items.retain(|item| match *item {
            ExportItem::Mass(i) => kept.contains(i as u64),
            ExportItem::Wavelength(k) => opts.rt.is_none_or(|(lo, hi)| wavelength_time[&k].is_some_and(|t| t >= lo && t <= hi)),
        });
        let mass = items.iter().filter(|item| matches!(item, ExportItem::Mass(_))).count();
        log::info!("filter: keeping {}/{} spectra", mass, total);
        if opts.rt.is_some() && !wavelength.is_empty() {
            log::info!("filter: keeping {}/{} wavelength spectra", items.len() - mass, wavelength.len());
        }
    }
    let mass_ids: std::collections::HashSet<String> = if wavelength.is_empty() {
        Default::default()
    } else {
        reader.get_index().iter().map(|(id, _)| id.to_string()).collect()
    };
    // The archive's spectra this export leaves out, by id. A precursor or scan naming one wrote a
    // `spectrumRef` to an element the mzML does not hold (small.RAW's MS2 spectra all named their
    // filtered-out MS1 under `--ms-level 2`), where rewriting the archive nulls the reference. A
    // chromatogram's precursor names a spectrum the same way. Empty when every spectrum is written.
    let written: std::collections::HashSet<usize> =
        items.iter().filter_map(|item| if let ExportItem::Mass(i) = *item { Some(i) } else { None }).collect();
    let left_out: std::collections::HashSet<String> =
        reader.get_index().iter().filter(|&(_, &i)| !written.contains(&(i as usize))).map(|(id, _)| id.to_string()).collect();
    let mut unreferenced = 0usize;

    // Guard before writer: `w` is dropped first (the handle closes), then the guard removes the tmp.
    // Sibling mzML prologues — change one, look at the other three: `convert_to_mzml`,
    // `filter_mzpeak_to_mzml`, `write_native_mzml`, `write_agilent_profile_mzml`. They are NOT one
    // helper on purpose: the four differ in whether they copy the reader's metadata, whether they
    // open the spectrumList here, and whether the count is exact or an upper bound, so a shared
    // prologue would take more parameters than the copies have lines. The EPILOGUE is shared
    // ([`finish_mzml`]), because there the four were identical.
    let tmp = mzml_tmp_path(output);
    let tmp_guard = TmpGuard::new(&tmp);
    // What the index states about the run: the file's content and source files, the instrument
    // configurations, the software and processing history, the samples, the scan settings (an
    // imaging run's grid and pixel size) and the run itself. The vendored reader restores none of
    // these lists, and through 0.17.0-rc.1 the export took the file content and the scan settings
    // alone: an LTQ-FT run's 976 FTMS scans named an `IC2` the export did not declare, and no
    // archive's export named its instrument, its acquisition software, its sample or the file it
    // was converted from.
    let archived = reader.file_index().as_file_metadata().unwrap_or_else(|e| {
        log::warn!("{}: run metadata not read from the index ({e}); exported without", input.display());
        Default::default()
    });
    let contents = archived.file_description().contents.clone();
    let scan_settings = archived.scan_settings().cloned().unwrap_or_default();
    // The imaging vocabulary as the archive declares it; an archive that states imaging terms
    // without declaring it — in its file content, in its scan settings, or as the pixel positions
    // of an archive marked as imaging (`metadata.imaging`), which the reader hands over as
    // `IMS:1000050/51` on the scans — gets the converter's pinned entry.
    let cv_list = reader.file_index().metadata.get("cv_list");
    let is_ims = |p: &Param| p.curie().is_some_and(|c| c.controlled_vocabulary == mzdata::params::ControlledVocabulary::IMS);
    let marked = reader.file_index().metadata.get("imaging").is_some_and(|m| m["is_imaging"] == true);
    let ims = mzml_header::Cv::from_cv_list(cv_list, "IMS").or_else(|| {
        (marked || contents.iter().any(is_ims) || scan_settings.iter().any(|s| s.iter_params().any(is_ims))).then(mzml_header::Cv::ims)
    });
    let run = mzml_header::RunCell::default();
    // The contacts the archive holds (`file_description.contacts`, written under `--keep-contact`):
    // the export states them as the archive does, flag or not.
    let contacts: Vec<String> = mzml_contact::from_index(reader.file_index().metadata.get("file_description")).iter().map(mzml_contact::Contact::xml).collect();
    if !contacts.is_empty() {
        log::info!("{} contact(s) of the archive's file_description are written into the export's <fileDescription>", contacts.len());
    }
    let extra_cvs = cv_list.and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter_map(|cv| cv["id"].as_str())
        .filter(|id| !matches!(*id, "MS" | "UO" | "IMS" | "MZP"))
        .filter_map(|id| mzml_header::Cv::from_cv_list(cv_list, id));
    let mut w = mzdata::io::mzml::MzMLWriter::new(mzml_sink(&tmp, ims.into_iter().chain(extra_cvs), &run, contacts)?);
    w.copy_metadata_from(&archived);
    w.scan_settings = scan_settings;
    // The archive itself is a source of this file too: listed after the files it lists, with its
    // SHA-1, and never the default — that stays the archive's own (the raw file it was made from).
    {
        let sources = &mut w.file_description_mut().source_files;
        let mut taken: std::collections::HashSet<String> = sources.iter().map(|sf| sf.id.clone()).collect();
        let archive = input_source_file(input, free_id("mzpeak_archive", &mut taken));
        sources.push(archive);
    }
    // The references of the index's own lists, checked as an mzML source's are: an archive of this
    // version holds none that dangles, one written before 0.17.0 from such a source does.
    let mut index_refs = mzml_refs::DanglingRefs::check_metadata(&mut w, None);
    // A clock the vendor states without a zone is kept in the `acquisition_time` block.
    let wall_clock = reader.file_index().metadata.get("acquisition_time").and_then(|b| b["wall_clock"].as_str()).map(str::to_string);
    prepare_mzml_header(&mut w, input, wall_clock, &run);
    let mut configurations = MzmlScanConfigurations::of(&w);
    // The scans stored without a configuration — a reference the import dropped — which the reader
    // hands over as configuration 0: marked again, so each is written under the run's default, as
    // the direct export of the source writes it, not under `IC1` whatever the default is.
    let unconfigured = filter::scans_without_configuration(&reader, false)?;
    let unconfigured_wavelength =
        if wavelength.is_empty() { Default::default() } else { filter::scans_without_configuration(&reader, true)? };
    let unconfigure = |descr: &mut mzdata::spectrum::SpectrumDescription, positions: Option<&Vec<usize>>| {
        for &at in positions.into_iter().flatten() {
            if let Some(scan) = descr.acquisition.scans.get_mut(at) {
                scan.instrument_configuration_id = mzpeak_prototyping::writer::NO_INSTRUMENT_CONFIGURATION;
            }
        }
    };
    w.set_spectrum_count(items.len() as u64);
    w.start_spectrum_list().map_err(|e| anyhow!("opening mzML spectrumList: {e}"))?;
    // A timsTOF archive keeps each peak's 1/K0 in its peak facet (`mean_inverse_reduced_ion_mobility`),
    // and the reader's peak list has no room for it: through 0.16.0 every such spectrum was exported
    // with m/z and intensity only. Such a spectrum is exported from the facet's arrays instead.
    let peak_mobility = reader.metadata.peak_array_indices().is_some_and(|a| a.has_ion_mobility());
    // So is a spectrum of a peak facet whose intensity column is not a 32-bit float — 64-bit floats
    // in a `--lossless` archive, which stores a centroid spectrum's own arrays, or one whose first
    // spectra were profile; 32- or 64-bit integers in a `--lossless` archive of an integer source or
    // a timsTOF archive: the peak list's intensity is a 32-bit float, and the export of an archive
    // that holds 15.1 wrote 15.100000381, of one that holds the 32-bit integer 80,299,922 wrote
    // 80,299,920 as a 32-bit float (every integer above 2^24 is at risk), without a word. The
    // integers are written as 64-bit floats ([`widen_integer_intensities`]).
    let peak_wide = reader.metadata.peak_array_indices().is_some_and(|a| {
        a.iter().any(|e| e.array_type == ArrayType::IntensityArray && matches!(e.data_type, DataType::Float64 | DataType::Int32 | DataType::Int64))
    });
    // A spectrum without a peak gets arrays of length 0 in the types a spectrum of its kind with
    // peaks is exported in: a profile spectrum's are its data facet's columns; a centroid spectrum's
    // are its peak facet's where the export takes the facet's arrays (`peak_mobility`, `peak_wide`)
    // and the reader's peak list's (64-bit m/z, 32-bit intensity) otherwise; through 0.17.0-rc.2
    // every empty spectrum got a 64-bit m/z and a 32-bit float intensity array whatever its facet
    // holds.
    let empty_types = (
        facet_array_types(Some(reader.metadata.spectrum_array_indices()), true),
        facet_array_types(reader.metadata.peak_array_indices(), peak_mobility || peak_wide),
    );
    // MS2 spectra that are whole frames (an ims-compact archive): precursors, but no window limits
    // of their own. Counted, and named once the export is done. Only such an archive is counted —
    // the ims-compact lanes are the one writer of the `ims_calibration` block: an MS2 spectrum of
    // any other source with a mobility array but no limits (a pwiz mzML that states none) lacked
    // them in its source as well, and the warning's advice (export the `.d`, or a
    // `--no-ims-compact` archive) does not apply to it.
    let ims_compact = reader.file_index().metadata.contains_key("ims_calibration");
    let mut whole_frames = 0usize;
    // 64-bit integer intensities beyond 2^53, which the 64-bit floats they are written as cannot
    // hold exactly ([`widen_integer_intensities`]).
    let mut inexact_intensities = 0usize;
    // An archive holds a 0 injection time, selected-ion intensity or collision energy as null: none
    // is stated. It stores a time for every spectrum, 0 where the source stated none, and only an
    // imaging archive's marker says which it is (`imaging.provenance.time`, for the run as a whole):
    // there no spectrum gets a `scan start time` nobody stated (all 1,196 of the Thaliana run's).
    let untimed = reader.file_index().metadata.get("imaging").is_some_and(imaging::states_no_time);
    let stated = if untimed { mzml_unstated::Zeros::NONE } else { mzml_unstated::Zeros::TIME };
    for item in &items {
        match *item {
            ExportItem::Mass(i) => {
                let mut spec = reader
                    .get_spectrum_by_index(i)
                    .ok_or_else(|| anyhow!("spectrum {i} vanished between metadata and data passes"))?;
                let from_arrays = (peak_mobility || peak_wide) && with_peak_facet_arrays(&mut reader, i, &mut spec, peak_wide)?;
                if !from_arrays && spec.peaks.as_ref().is_none_or(|p| p.is_empty()) && spec.arrays.as_ref().is_none_or(|a| a.is_empty()) {
                    let (mz, intensity) = match spec.signal_continuity() {
                        mzdata::spectrum::SignalContinuity::Profile => empty_types.0,
                        _ => empty_types.1,
                    };
                    spec.peaks = None;
                    spec.arrays = Some(empty_signal_arrays(mz, intensity));
                }
                if from_arrays && peak_mobility && ims_compact {
                    let d = spec.description();
                    if !d.precursor.is_empty() && !d.params.iter().any(|p| p.name == "ion mobility lower limit") {
                        whole_frames += 1;
                    }
                }
                correct_reader_terms(spec.description_mut());
                demote_mzp_params(spec.description_mut());
                unconfigure(spec.description_mut(), unconfigured.get(&(i as u64)));
                index_refs.check_scans(spec.description_mut());
                configurations.apply(spec.description_mut());
                encode_source_file_ref(spec.description_mut());
                unreferenced += drop_references_to(spec.description_mut(), &left_out);
                if let Some(arrays) = spec.arrays.as_mut() {
                    strip_grid_axis(arrays);
                    inexact_intensities += widen_integer_intensities(arrays).map_err(|e| anyhow!("spectrum {i}: intensity array: {e}"))?;
                }
                write_mzml_spectrum(&mut w, &mut spec, stated).map_err(|e| anyhow!("writing spectrum {i} to mzML: {e}"))?;
            }
            ExportItem::Wavelength(k) => {
                let mut spec = reader
                    .get_wavelength_spectrum(k as usize)
                    .ok_or_else(|| anyhow!("wavelength spectrum {k} vanished between metadata and data passes"))?;
                if mass_ids.contains(spec.id()) {
                    bail!("wavelength spectrum {:?} has a mass spectrum's id, and an mzML indexes one element per id", spec.id());
                }
                let descr = spec.description_mut();
                demote_mzp_params(descr);
                unconfigure(descr, unconfigured_wavelength.get(&k));
                configurations.apply(descr);
                // The archive's summary columns are computed from the arrays when it is written, and its
                // reader hands each back as a parameter. Import drops what a source stated for the total
                // ion current, base peak and lambda max (the archive of ProteoWizard's Waters PDA file no
                // longer holds its stated TIC), and keeps a stated observed wavelength range in the
                // parameters, after the computed copy. So every copy of the first four goes, and of the
                // range only a stated copy stays: a source that stated none gains none.
                descr.params.retain(|p| !p.curie().is_some_and(|c| IMPORT_COMPUTED_WAVELENGTH_SUMMARIES.contains(&c)));
                for range in [curie!(MS:1000619), curie!(MS:1000618)] {
                    if let Some(computed) = descr.params.iter().position(|p| p.curie() == Some(range)) {
                        descr.params.remove(computed);
                    }
                }
                // An archive without its wavelength scans facet (`--drop-aux` can take it) gives the
                // spectrum no scan, and so no time, where the metadata facet has one.
                if descr.acquisition.scans.is_empty() {
                    if let Some(t) = wavelength_time[&k] {
                        let mut scan = mzdata::spectrum::ScanEvent::default();
                        scan.start_time = t;
                        scan.instrument_configuration_id = configurations.default;
                        descr.acquisition.scans.push(scan);
                    }
                }
                write_wavelength_spectrum(&mut w, &mut spec)?;
            }
        }
    }
    index_refs.warn_mzml(input, "archive");
    configurations.report();
    if whole_frames > 0 {
        log::warn!(
            "{whole_frames} MS2 spectra are whole timsTOF frames (an ims-compact archive): each is \
             written as ONE spectrum, with the precursor of every isolation window the frame holds \
             and a mobility array over the whole frame, but no ion mobility limits of its own. A \
             reader that assigns precursors by mobility window (OpenSWATH's diaPASEF mode) needs one \
             spectrum per window: convert the .d with --to mzml, or export a --no-ims-compact archive"
        );
    }

    // Carry the archive's chromatograms across. Without this the lane emitted ONLY the writer's
    // synthesized TIC/base-peak summary: on a 300-chromatogram SIM/SRM run, 299 quantitative traces
    // vanished on export even though they were stored intact in `chromatograms_data.parquet`. The
    // convert lane has always done this (`write_source_chromatograms_mzml`); this one never did.
    // The archive's own TIC/base-peak go across too; the writer's summary is added only for the
    // kind the archive lacks.
    let n_chrom = mzdata::prelude::ChromatogramSource::count_chromatograms(&reader);
    let chromatogram_ids: std::collections::HashSet<String> = reader
        .load_all_chromatogram_metadata()?.as_deref().unwrap_or_default()
        .iter().map(|c| c.id.clone()).collect();
    let mut chroms: Vec<Chromatogram> = Vec::with_capacity(n_chrom);
    for i in 0..n_chrom {
        let mut c = mzdata::prelude::ChromatogramSource::get_chromatogram_by_index(&mut reader, i)
            .ok_or_else(|| anyhow!("could not read stored chromatogram {i} during mzML export"))?;
        c.description_mut().precursor.iter_mut().for_each(correct_reader_ion_terms);
        mzml_unstated::mark_precursors(c.description_mut().precursor.iter_mut(), mzml_unstated::Zeros::NONE);
        demote_mzp_params_chrom(c.description_mut());
        // A precursor's `spectrumRef`, which the archive keeps beside the chromatogram namespace.
        let index = reader.get_index();
        restore_chromatogram_references(c.description_mut(), |id| index.get(id).is_some(), |id| chromatogram_ids.contains(id));
        unreferenced += drop_precursor_references(&mut c.description_mut().precursor, &left_out);
        if let Some(window) = opts.rt {
            cut_chromatogram_to_window(&mut c, window);
        }
        // The chromatogram facet's integer intensity column (an mzML source's integer chromatograms
        // keep their type in a default archive as in a `--lossless` one) leaves as 64-bit floats like
        // a spectrum's: OpenMS 3.5 decodes an integer-encoded chromatogram intensity array as empty
        // and refuses the file (`The length of RT and intensity values of chromatogram ... differ`);
        // through 0.17.0-rc.2 the export wrote the integers.
        inexact_intensities +=
            widen_integer_intensities(&mut c.arrays).map_err(|e| anyhow!("chromatogram {:?}: intensity array: {e}", c.id()))?;
        chroms.push(c);
    }
    if inexact_intensities > 0 {
        log::warn!(
            "{inexact_intensities} 64-bit integer intensities exceed 2^53 and are rounded to the nearest 64-bit float: \
             mzML consumers (OpenMS 3.5) refuse an integer-encoded intensity array, so an archive's integer intensities \
             are exported as 64-bit floats"
        );
    }
    if unreferenced > 0 {
        log::warn!(
            "{unreferenced} precursor or scan references named a spectrum this export leaves out; their \
             spectrumRef is not written"
        );
    }
    write_source_chromatograms_mzml(&mut w, chroms.into_iter())?;

    finish_mzml(w, tmp_guard, output)
}

/// Clear the spectrum references of `descr` that name one of `left_out` — a precursor's
/// `precursor_id` and a scan's `spectrum_reference`, each written as a `spectrumRef`. How many.
fn drop_references_to(descr: &mut mzdata::spectrum::SpectrumDescription, left_out: &std::collections::HashSet<String>) -> usize {
    let mut dropped = drop_precursor_references(&mut descr.precursor, left_out);
    for scan in descr.acquisition.scans.iter_mut() {
        if scan.spectrum_reference.as_deref().is_some_and(|id| left_out.contains(id)) {
            scan.spectrum_reference = None;
            dropped += 1;
        }
    }
    dropped
}

/// Clear the `precursor_id` of each of `precursors` — a spectrum's or a chromatogram's — that names one
/// of `left_out`. How many.
fn drop_precursor_references(precursors: &mut [mzdata::spectrum::Precursor], left_out: &std::collections::HashSet<String>) -> usize {
    let mut dropped = 0;
    for precursor in precursors {
        if precursor.precursor_id.as_deref().is_some_and(|id| left_out.contains(id)) {
            precursor.precursor_id = None;
            dropped += 1;
        }
    }
    dropped
}

/// Give a spectrum read from an archive's peak facet that facet's ARRAYS in place of the reader's
/// peak list when they hold each peak's ion mobility, which the list (`CentroidPeak`: m/z,
/// intensity) has no room for, or — `wide` — an intensity that is not a 32-bit float (a 64-bit
/// float, a 32- or 64-bit integer), which the list's 32-bit float would round. Returns whether the
/// spectrum's signal was replaced. The arrays come back in the facet's own order and types: they
/// are put in m/z order, as the peak list was, and keep their types here (the caller widens an
/// integer intensity array to 64-bit floats, [`widen_integer_intensities`]; through 0.17.0-rc.2 it
/// became the 32-bit floats the peak list held, which changes every value above 2^24); the m/z and
/// 1/K0 arrays are the ones the reader decodes for the peak list too (on a timsTOF archive, from
/// the grid rows through the frame's vendor models).
fn with_peak_facet_arrays(
    reader: &mut mzpeak_prototyping::MzPeakReader,
    index: usize,
    spec: &mut MultiLayerSpectrum,
    wide: bool,
) -> Result<bool> {
    if spec.peaks.is_none() || spec.arrays.as_ref().is_some_and(|a| !a.is_empty()) {
        return Ok(false);
    }
    let Some(mut arrays) = reader
        .get_spectrum_peak_arrays_for(index as u64)
        .with_context(|| format!("reading the peak arrays of spectrum {index}"))?
    else {
        return Ok(false);
    };
    if !(arrays.has_ion_mobility() || wide) || !arrays.has_array(&ArrayType::MZArray) {
        return Ok(false);
    }
    strip_grid_axis(&mut arrays);
    let sorted = arrays
        .mzs()
        .map_err(|e| anyhow!("spectrum {index}: m/z array: {e}"))?
        .windows(2)
        .all(|w| w[0] <= w[1]);
    if !sorted {
        arrays
            .sort_by_array(&ArrayType::MZArray)
            .map_err(|e| anyhow!("spectrum {index}: sorting by m/z: {e}"))?;
    }
    spec.peaks = None;
    spec.arrays = Some(arrays);
    Ok(true)
}

/// Summary values the vendored writer computes for every wavelength spectrum from its arrays, and its
/// reader hands back as parameters: total ion current, base peak intensity, base peak m/z, lambda max.
const IMPORT_COMPUTED_WAVELENGTH_SUMMARIES: [mzdata::params::CURIE; 4] =
    [curie!(MS:1000285), curie!(MS:1000505), curie!(MS:1000504), curie!(MS:1003812)];

/// One element of an archive → mzML export's spectrumList, by its index in its own facet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ExportItem {
    Mass(usize),
    Wavelength(u64),
}

/// The wavelength (UV/PDA) spectra an archive → mzML export writes, as `(index, time)` in facet order;
/// empty when there are none to write.
///
/// `--ms-level` leaves them all out: a wavelength spectrum has no MS level, and in an MS2 slice for a
/// search engine one reads as MS1 profile data with its wavelengths as m/z (OpenMS takes a spectrum
/// stating no level for level 1). `--rt` keeps those inside the window (`filter_mzpeak_to_mzml`).
/// Filtering into an archive applies the same two rules (`filter::run`).
fn exported_wavelength_spectra(reader: &mzpeak_prototyping::MzPeakReader, opts: &filter::FilterOpts) -> Result<Vec<(u64, Option<f64>)>> {
    let listed = reader.len_wavelength_spectra();
    if listed == 0 {
        return Ok(Vec::new());
    }
    if !opts.ms_levels.is_empty() {
        log::warn!("--ms-level leaves out the {listed} wavelength (UV/PDA) spectra, which have no MS level");
        return Ok(Vec::new());
    }
    Ok(filter::metadata_index_times(reader, true)?.unwrap_or_default())
}

/// The export's spectrum order: the wavelength spectra in time order, each before the first mass
/// spectrum it precedes in time; a tie goes to the mass spectrum, and one without a finite time goes
/// at the end. The mass spectra keep their facet order: a native SciEX archive stores them
/// experiment-major, not in time order. A source that lists every mass spectrum first (ProteoWizard's
/// Agilent DAD files) comes out interleaved; the order of the two kinds does not matter (2026-09-13).
fn interleave_by_time(mass: &[(usize, Option<f64>)], wavelength: &[(u64, Option<f64>)]) -> Vec<ExportItem> {
    let (mut timed, untimed): (Vec<&(u64, Option<f64>)>, Vec<&(u64, Option<f64>)>) =
        wavelength.iter().partition(|(_, t)| t.is_some_and(f64::is_finite));
    timed.sort_by(|a, b| a.1.unwrap().total_cmp(&b.1.unwrap()).then(a.0.cmp(&b.0)));
    let mut timed = timed.into_iter().peekable();
    let mut items = Vec::with_capacity(mass.len() + wavelength.len());
    for &(i, t) in mass {
        while let Some(&&(k, Some(w))) = timed.peek() {
            if !t.is_some_and(|t| w < t) {
                break;
            }
            items.push(ExportItem::Wavelength(k));
            timed.next();
        }
        items.push(ExportItem::Mass(i));
    }
    items.extend(timed.chain(untimed).map(|&(k, _)| ExportItem::Wavelength(k)));
    items
}

/// Write one mass spectrum of an mzML export. Every lane's mass spectra go through here
/// ([`convert_to_mzml`], [`filter_mzpeak_to_mzml`], [`write_native_mzml_with`],
/// `write_agilent_profile_mzml`), so the four state the same things the same way:
///
/// * nothing nobody stated ([`mzml_unstated`]): no polarity for a spectrum whose polarity is unknown,
///   and no `scan start time`, `ion injection time`, `peak intensity` or `collision energy` of 0
///   unless `stated` says that 0 is a stated value;
/// * no observed m/z range that is not a number: mzdata's Thermo reader states `lowest observed m/z`
///   inf and `highest observed m/z` -inf for a scan without a peak (570 such values on the 285 empty
///   MS2 spectra of `SZB8102938.RAW`);
/// * its signal as [`mzml_signal`] hands it over;
/// * a point of the summed TIC and base-peak chromatograms for an MS1 spectrum only, from the signal
///   written ([`chromatogram_summary`]): what a conversion to an archive synthesizes (`Ms1Chroms`), so
///   the chromatogram a direct export sums and the one an archive holds are the same. mzdata's writer
///   adds a point for every spectrum it writes, from the spectrum's stated total ion current where it
///   has one: on ProteoWizard's `swath.api-sample-centroid.mzML` the direct export's base-peak trace
///   had 201 points, the archive's 15. The point of a spectrum that states no start time carries no
///   time (NaN), for [`summary_over_stated_times`] to settle once the run is written: a conversion
///   synthesizes no pair for a run none of whose spectra states a time (`states_scan_times`).
fn write_mzml_spectrum<W: Write>(
    w: &mut mzdata::io::mzml::MzMLWriter<W>,
    spec: &mut MultiLayerSpectrum,
    stated: mzml_unstated::Zeros,
) -> io::Result<()> {
    // Before the marks: a time nobody stated is not a number after them.
    let time = spec.start_time();
    let time = if stated.states_time(time) { time } else { f64::NAN };
    let descr = spec.description_mut();
    mzml_unstated::mark_spectrum(descr, stated);
    descr.params.retain(|p| {
        !(matches!(p.curie(), Some(curie!(MS:1000527)) | Some(curie!(MS:1000528))) && p.to_f64().is_ok_and(|v| !v.is_finite()))
    });
    let empty = mzml_signal(spec);
    let point = (spec.ms_level() == 1).then(|| (time, chromatogram_summary(spec)));
    let (tic, bic) = (std::mem::take(&mut w.tic_collector), std::mem::take(&mut w.bic_collector));
    let written = with_empty_arrays_uncompressed(w, empty, |w| mzml_ascii::write_spectrum(w, spec));
    (w.tic_collector, w.bic_collector) = (tic, bic);
    if let Some((time, (tic, base_peak))) = point {
        w.tic_collector.add(time, tic as f32);
        w.bic_collector.add(time, base_peak as f32);
    }
    written.map(|_| ())
}

/// Hand a mass spectrum's signal to mzdata's mzML writer so that a spectrum without a point is
/// written as the schema has it and as other readers take it: with an m/z and an intensity array of
/// length 0, each with an empty `<binary>`. Returns the arrays of length 0, for
/// [`with_empty_arrays_uncompressed`].
///
/// The writer prints `<binaryDataArrayList count="0">` for a spectrum that holds no arrays (the
/// archive reader's empty spectrum: 285 of them in the export of `SZB8102938.mzpeak`), which the mzML
/// schema does not allow, and for an empty peak list two arrays whose payload is the zlib stream of
/// nothing. A spectrum without a peak gets its arrays here, in the types the writer gives a peak
/// list; arrays a source stated stay, in their own types ([`empty_arrays_for_mzml`]).
fn mzml_signal(spec: &mut MultiLayerSpectrum) -> Vec<(ArrayType, BinaryDataArrayType)> {
    let no_peaks = spec.peaks.as_ref().is_none_or(|p| p.is_empty()) && spec.deconvoluted_peaks.as_ref().is_none_or(|p| p.is_empty());
    if !no_peaks {
        return Vec::new();
    }
    spec.peaks = None;
    spec.deconvoluted_peaks = None;
    let arrays = spec.arrays.get_or_insert_with(BinaryArrayMap::new);
    if arrays.is_empty() {
        *arrays = empty_signal_arrays(BinaryDataArrayType::Float64, BinaryDataArrayType::Float32);
    }
    empty_arrays_for_mzml(arrays)
}

/// An m/z and an intensity array of length 0, in the given types: the signal of a spectrum without
/// a peak ([`mzml_signal`]; an archive's export gives them the types of the spectrum's facet).
fn empty_signal_arrays(mz: BinaryDataArrayType, intensity: BinaryDataArrayType) -> BinaryArrayMap {
    let mut arrays = BinaryArrayMap::new();
    let mut mz = DataArray::wrap(&ArrayType::MZArray, mz, Vec::new());
    mz.unit = Unit::MZ;
    arrays.add(mz);
    let mut intensity = DataArray::wrap(&ArrayType::IntensityArray, intensity, Vec::new());
    intensity.unit = Unit::DetectorCounts;
    arrays.add(intensity);
    arrays
}

/// The binary types a spectrum of an archive facet is exported in. Where the facet's arrays are what
/// is exported (`from_arrays`: every profile spectrum; a centroid spectrum of a peak facet that holds
/// a mobility column or an intensity column that is no 32-bit float, [`with_peak_facet_arrays`]) —
/// the m/z and intensity column's own type where it is a 32- or 64-bit float, 64-bit float where it
/// is a 32- or 64-bit integer ([`widen_integer_intensities`]), and the types the reader's peak list
/// has (64-bit m/z, 32-bit intensity) for any other column (a grid facet's integer `tof` axis, which
/// the reader decodes to 64-bit m/z) or no facet at all. Otherwise the peak list's types, which every
/// centroid spectrum of the archive with a peak is written in (a `--lossless` archive of a 32-bit
/// source: its empty centroid spectrum gets the 64-bit m/z its siblings with peaks get, not the
/// facet's 32-bit).
fn facet_array_types(
    index: Option<&mzpeak_prototyping::buffer_descriptors::ArrayIndex>,
    from_arrays: bool,
) -> (BinaryDataArrayType, BinaryDataArrayType) {
    let typed = |kind: ArrayType, fallback: BinaryDataArrayType| {
        index
            .filter(|_| from_arrays)
            .and_then(|a| a.iter().find(|e| e.array_type == kind && e.transform.is_none()))
            .and_then(|e| match e.data_type {
                DataType::Float32 => Some(BinaryDataArrayType::Float32),
                DataType::Float64 | DataType::Int32 | DataType::Int64 => Some(BinaryDataArrayType::Float64),
                _ => None,
            })
            .unwrap_or(fallback)
    };
    (typed(ArrayType::MZArray, BinaryDataArrayType::Float64), typed(ArrayType::IntensityArray, BinaryDataArrayType::Float32))
}

/// Write an archive's 32- or 64-bit integer intensity array, a spectrum's or a chromatogram's, as
/// 64-bit floats — exact for every 32-bit integer and every 64-bit one below 2^53; returns how many
/// values are beyond that. mzML allows an integer-encoded array, but OpenMS 3.5 refuses the file
/// (`Encoding intensity array as integer is not allowed` for a spectrum's, the source mzML with such
/// arrays included; a chromatogram's it decodes as empty and refuses over the length), and an
/// archive's export has to load there. Through 0.17.0-rc.2 a peak facet's integers became 32-bit
/// floats through the reader's peak list (every value above 2^24 changed) and a profile or
/// chromatogram facet's were written as the integers they are.
fn widen_integer_intensities(arrays: &mut BinaryArrayMap) -> Result<usize> {
    let Some(intensity) = arrays.get_mut(&ArrayType::IntensityArray) else { return Ok(0) };
    let inexact = match intensity.dtype {
        BinaryDataArrayType::Int32 => 0,
        BinaryDataArrayType::Int64 => intensity.to_i64()?.iter().filter(|v| v.unsigned_abs() > (1u64 << 53)).count(),
        _ => return Ok(0),
    };
    intensity.store_as(BinaryDataArrayType::Float64)?;
    Ok(inexact)
}

/// Give every array of length 0 an empty payload, and say which they are: written through
/// [`with_empty_arrays_uncompressed`], each is `encodedLength="0"`, `no compression` and
/// `<binary></binary>`. mzdata's writer compresses a decoded array whatever its length, and the zlib
/// stream of nothing is 8 bytes (`eNoDAAAAAAE=`): valid, but OpenMS 3.5 fails to inflate it to an
/// integer array (`Parsing error: 'Decompression error?'`) and refused the whole file — the exports
/// of the five corpus archives that hold an empty chromatogram with a 64-bit integer `ms level`
/// array. An array that came in as that stream of nothing (an export of this tool's, converted
/// again) is emptied too.
fn empty_arrays_for_mzml(arrays: &mut BinaryArrayMap) -> Vec<(ArrayType, BinaryDataArrayType)> {
    use mzdata::spectrum::bindata::BinaryCompressionType;
    let mut empty = Vec::new();
    for (_, array) in arrays.iter_mut() {
        let nothing = array.data.is_empty()
            || (array.compression == BinaryCompressionType::Zlib && array.data.len() <= 16 && array.decode().is_ok_and(|d| d.is_empty()));
        if nothing {
            array.data.clear();
            array.compression = BinaryCompressionType::NoCompression;
            empty.push((array.name.clone(), array.dtype));
        }
    }
    empty
}

/// Write one spectrum or chromatogram with its arrays of length 0 (`empty`, from
/// [`empty_arrays_for_mzml`]) declared and written as `no compression`. The writer names an array's
/// compression by its type and data type, not per array, and copies the payload of an array already
/// in that compression as it is: for this one element those arrays are uncompressed, so the empty
/// payload is what the element states it is (an empty string is no zlib stream). Every other array
/// keeps the writer's compression, and so does the next element.
fn with_empty_arrays_uncompressed<W: Write, T>(
    w: &mut mzdata::io::mzml::MzMLWriter<W>,
    empty: Vec<(ArrayType, BinaryDataArrayType)>,
    write: impl FnOnce(&mut mzdata::io::mzml::MzMLWriter<W>) -> T,
) -> T {
    if empty.is_empty() {
        return write(w);
    }
    let compression = w.data_array_compression.clone();
    for (name, dtype) in empty {
        w.set_compression_method(name, dtype, mzdata::spectrum::bindata::BinaryCompressionType::NoCompression);
    }
    let written = write(w);
    w.data_array_compression = compression;
    written
}

/// Write a UV/PDA observation in the open spectrum list. mzdata derives its default length
/// from m/z, while the wavelength array supplies the length here. Write the descriptors and
/// binary arrays directly so the absorbance does not contribute to the run's TIC or BPC.
fn write_wavelength_spectrum<W: Write>(
    w: &mut mzdata::io::mzml::MzMLWriter<W>,
    spec: &mut mzdata::spectrum::MultiLayerSpectrum,
) -> Result<()> {
    use mzdata::prelude::SpectrumLike;
    use quick_xml::events::{BytesEnd, BytesStart, Event};

    // The wavelength sink removes the polarity mzdata would otherwise invent with a warning.
    if spec.description().polarity == mzdata::spectrum::ScanPolarity::Unknown {
        spec.description_mut().polarity = mzdata::spectrum::ScanPolarity::Positive;
    }
    let empty = spec.arrays.as_mut().map(empty_arrays_for_mzml).unwrap_or_default();
    let no_arrays = BinaryArrayMap::new();
    let arrays = spec.arrays.as_ref().unwrap_or(&no_arrays);
    let mut summary = w.spectrum_has_summaries(spec);
    summary.count = arrays.get(&ArrayType::WavelengthArray).map(|a| a.data_len()).transpose()
        .map_err(|e| anyhow!("wavelength spectrum {}: {e}", spec.id()))?.unwrap_or(0);
    let written = with_empty_arrays_uncompressed(w, empty, |w| -> anyhow::Result<()> {
        let offset = w.stream_position()?;
        w.spectrum_offset_index.insert(spec.id().to_string(), offset);
        let mut tag = BytesStart::new("spectrum");
        let count = w.start_spectrum(spec, &mut tag, &summary)?;
        w.write_spectrum_descriptors(spec, &summary)?;
        mzml_ascii::write_arrays(w, arrays, count)?;
        w.write_event(Event::End(BytesEnd::new("spectrum")))?;
        Ok(())
    });
    written.with_context(|| format!("writing wavelength spectrum {} to mzML", spec.id()))
}

/// Cut a chromatogram to the `--rt` window `[lo, hi]` (minutes) as the `.mzpeak` filter lane cuts
/// `chromatograms_data`: a point stays when its time lies in the window, read in the unit its time
/// array states (an mzML-lane archive built by 0.11.5 or earlier holds seconds), and every other
/// array keeps the same points. A chromatogram whose arrays cannot be decoded, or differ in length
/// from its times, is left whole, with a warning.
fn cut_chromatogram_to_window(chrom: &mut Chromatogram, (lo, hi): (f64, f64)) {
    let Some(time) = chrom.arrays.get(&ArrayType::TimeArray) else { return };
    let per_minute = match time.unit {
        Unit::Second => 60.0,
        Unit::Millisecond => 60_000.0,
        _ => 1.0,
    };
    let (lo, hi) = (lo * per_minute, hi * per_minute);
    let keep: Option<Vec<bool>> = time.to_f64().ok().map(|t| t.iter().map(|&v| v >= lo && v <= hi).collect());
    let id = chrom.id().to_string();
    let Some(keep) = keep.filter(|keep| {
        chrom.arrays.iter_mut().all(|(_, a)| {
            let width = a.dtype.size_of();
            a.decode_and_store().is_ok() && width > 0 && a.data.len() == keep.len() * width
        })
    }) else {
        log::warn!("chromatogram {id:?}: its arrays cannot be cut to the --rt window; written whole");
        return;
    };
    for (_, array) in chrom.arrays.iter_mut() {
        let width = array.dtype.size_of();
        let kept: Vec<u8> = array.data.chunks_exact(width).zip(&keep).filter(|(_, k)| **k).flat_map(|(c, _)| c.iter().copied()).collect();
        let mut cut = DataArray::wrap(&array.name, array.dtype, kept);
        cut.unit = array.unit;
        cut.params = array.params.take();
        *array = cut;
    }
}

/// Write a native reader's spectra (via a `spectrum(i)` closure) to an mzML. The mzML writer emits its
/// own TIC + base-peak summary at close (matching the mzPeak path's synthesized TIC/BPC); the only
/// vendor chromatograms written beside them are a Bruker `.d`'s HyStar device traces.
fn write_native_mzml(
    input: &Path,
    output: &Path,
    len: usize,
    spectrum: impl FnMut(usize) -> Result<mzdata::spectrum::MultiLayerSpectrum>,
) -> Result<()> {
    write_native_mzml_with(input, output, len, None, spectrum)
}

/// [`write_native_mzml`] for a reader whose scans carry their pixel as imaging params (a Waters
/// imaging `.raw`): `grid`, the scan settings those positions are indices of, becomes the export's
/// `<scanSettingsList>`, and the `IMS` vocabulary is declared in its `<cvList>`. Without a grid the
/// reader writes no position, and the header is the one every other native export has. Through
/// 0.16.0, and in the first cut of the header sink, this lane wrote `cvRef="IMS"` positions under a
/// `<cvList>` of MS and UO and no grid at all.
fn write_native_mzml_with(
    input: &Path,
    output: &Path,
    len: usize,
    grid: Option<mzdata::meta::ScanSettings>,
    mut spectrum: impl FnMut(usize) -> Result<mzdata::spectrum::MultiLayerSpectrum>,
) -> Result<()> {
    if len == 0 {
        bail!("no spectra in {}", input.display());
    }
    // Guard before writer: `w` is dropped first (the handle closes), then the guard removes the tmp.
    // Sibling mzML prologues — change one, look at the other three: `convert_to_mzml`,
    // `filter_mzpeak_to_mzml`, `write_native_mzml`, `write_agilent_profile_mzml`. They are NOT one
    // helper on purpose: the four differ in whether they copy the reader's metadata, whether they
    // open the spectrumList here, and whether the count is exact or an upper bound, so a shared
    // prologue would take more parameters than the copies have lines. The EPILOGUE is shared
    // ([`finish_mzml`]), because there the four were identical.
    let tmp = mzml_tmp_path(output);
    let tmp_guard = TmpGuard::new(&tmp);
    let run = mzml_header::RunCell::default();
    let mut w = mzdata::io::mzml::MzMLWriter::new(mzml_sink(&tmp, grid.as_ref().map(|_| mzml_header::Cv::ims()), &run, Vec::new())?);
    w.scan_settings.extend(grid);
    prepare_mzml_header(&mut w, input, None, &run);
    let n = max_spectra().map_or(len, |m| m.min(len));
    w.set_spectrum_count(n as u64);
    for i in 0..n {
        let mut spec = spectrum(i)?;
        // Native timsTOF readers attach MZP:1000006/7 to selected ions; mzML gets them as userParam.
        demote_mzp_params(spec.description_mut());
        write_mzml_spectrum(&mut w, &mut spec, mzml_unstated::Zeros::TIME)
            .map_err(|e| anyhow!("writing spectrum {i} to mzML: {e}"))?;
    }
    // A Bruker `.d`'s HyStar device traces, which its archive carries too ([`bruker_traces`]); no
    // other input has them. HyStar's own MS trace is kept, and the writer's TIC/BPC pair is added
    // only for the kind it does not cover.
    if input.is_dir() {
        write_source_chromatograms_mzml(&mut w, bruker_traces::read(input).into_iter().map(|t| t.chromatogram))?;
    }
    finish_mzml(w, tmp_guard, output)
}

/// Write an Agilent **profile** `.d` (`AcqData/MSProfile.bin`) to mzML on any platform, using the
/// pure-Rust reader (no msconvert / vendor SDK). Each stored profile point's flight-time bin is mapped
/// to m/z with the per-scan calibration, applying MassHunter's polynomial refinement when the scan
/// carries a calibration row (the value msconvert would emit); the raw integer counts become the
/// intensity array. The data is profile, so the spectra are marked as such.
#[cfg(not(windows))]
fn write_agilent_profile_mzml(
    mut reader: agilent_profile::AgilentProfileReader,
    input: &Path,
    output: &Path,
) -> Result<()> {
    // Guard before writer: `w` is dropped first (the handle closes), then the guard removes the tmp.
    // Sibling mzML prologues — change one, look at the other three: `convert_to_mzml`,
    // `filter_mzpeak_to_mzml`, `write_native_mzml`, `write_agilent_profile_mzml`. They are NOT one
    // helper on purpose: the four differ in whether they copy the reader's metadata, whether they
    // open the spectrumList here, and whether the count is exact or an upper bound, so a shared
    // prologue would take more parameters than the copies have lines. The EPILOGUE is shared
    // ([`finish_mzml`]), because there the four were identical.
    let tmp = mzml_tmp_path(output);
    let tmp_guard = TmpGuard::new(&tmp);
    let run = mzml_header::RunCell::default();
    let mut w = mzdata::io::mzml::MzMLWriter::new(mzml_sink(&tmp, None, &run, Vec::new())?);
    prepare_mzml_header(&mut w, input, None, &run);
    // Upper bound on the count attribute — empty/truncated segments are skipped while streaming
    // (matches write_native_mzml, which also uses the reader's record count).
    let cap = max_spectra();
    w.set_spectrum_count(cap.map_or(reader.len(), |m| m.min(reader.len())) as u64);

    let mut out_index = 0usize;
    while let Some(ps) = reader.next_spectrum()? {
        if cap.is_some_and(|m| out_index >= m) {
            break;
        }
        // Flight-time bin → m/z, applying the polynomial refinement when a calibration row is present
        // (identical math to the mzPeak grid lane's lossless gate).
        let row = reader.calib_row(ps.index);
        let uf = reader.poly_flags_for(ps.index);
        let mut mz: Vec<f64> = Vec::with_capacity(ps.tof_index.len());
        for &k in &ps.tof_index {
            let m = match row {
                Some(r) if r[0] != 0.0 => {
                    let (coeff, base) = (r[0], r[1]);
                    let t = base + (ps.grid.c0 + ps.grid.c1 * k as f64) / coeff;
                    let refined = agilent_profile::calibrated_mz(r, uf, t);
                    if refined > 0.0 { refined } else { ps.grid.mz(k) }
                }
                _ => ps.grid.mz(k),
            };
            mz.push(m);
        }
        let mut intensity: Vec<f32> = ps.intensity.iter().map(|&v| v as f32).collect();
        // The TOF axis can descend (grid.c1 < 0); m/z is monotonic in k, so one reverse restores the
        // ascending-m/z order mzML consumers expect.
        if mz.len() > 1 && mz[0] > mz[mz.len() - 1] {
            mz.reverse();
            intensity.reverse();
        }

        let mut arrays = BinaryArrayMap::new();
        let mut mz_da = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        mz_da.update_buffer(mz.as_slice()).map_err(|e| anyhow!("encoding m/z: {e}"))?;
        mz_da.unit = Unit::MZ;
        arrays.add(mz_da);
        let mut int_da =
            DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
        int_da.update_buffer(intensity.as_slice()).map_err(|e| anyhow!("encoding intensity: {e}"))?;
        int_da.unit = Unit::DetectorCounts;
        arrays.add(int_da);

        let mut descr = mzdata::spectrum::SpectrumDescription {
            id: format!("scanId={}", ps.index),
            index: out_index,
            ms_level: ps.ms_level,
            signal_continuity: mzdata::spectrum::SignalContinuity::Profile,
            ..Default::default()
        };
        let mut scan = mzdata::spectrum::ScanEvent::default();
        scan.start_time = ps.scan_time; // MSProfile scan_time is in minutes; mzdata wants minutes
        descr.acquisition.scans.push(scan);

        let mut spec = MultiLayerSpectrum::new(descr, Some(arrays), None, None);
        write_mzml_spectrum(&mut w, &mut spec, mzml_unstated::Zeros::TIME)
            .map_err(|e| anyhow!("writing spectrum {out_index} to mzML: {e}"))?;
        out_index += 1;
    }
    if out_index == 0 {
        bail!("no profile spectra in {}", input.display());
    }
    finish_mzml(w, tmp_guard, output)
}

/// A chromatogram type as the PSI-MS cvParam mzML states it with; `None` for an unknown type.
/// Written out rather than taken from mzdata's `ChromatogramType::to_curie`, which gives the
/// selected-ion-monitoring and selected-reaction-monitoring types MS:1000472 and MS:1000473 (two
/// Agilent instrument models) where its own `from_accession` reads MS:1001472 and MS:1001473.
fn chromatogram_type_param(kind: ChromatogramType) -> Option<Param> {
    use ChromatogramType as C;
    let (name, curie) = match kind {
        C::TotalIonCurrentChromatogram => ("total ion current chromatogram", curie!(MS:1000235)),
        C::BasePeakChromatogram => ("basepeak chromatogram", curie!(MS:1000628)),
        C::SelectedIonCurrentChromatogram => ("selected ion current chromatogram", curie!(MS:1000627)),
        C::SelectedIonMonitoringChromatogram => ("selected ion monitoring chromatogram", curie!(MS:1001472)),
        C::SelectedReactionMonitoringChromatogram => ("selected reaction monitoring chromatogram", curie!(MS:1001473)),
        C::AbsorptionChromatogram => ("absorption chromatogram", curie!(MS:1000812)),
        C::EmissionChromatogram => ("emission chromatogram", curie!(MS:1000813)),
        C::ElectromagneticRadiationChromatogram => ("electromagnetic radiation chromatogram", curie!(MS:1000811)),
        C::FlowRateChromatogram => ("flow rate chromatogram", curie!(MS:1003020)),
        C::PressureChromatogram => ("pressure chromatogram", curie!(MS:1003019)),
        C::TemperatureChromatogram => ("temperature chromatogram", curie!(MS:1002715)),
        C::Unknown => return None,
    };
    Some(Param::builder().name(name).curie(curie).build())
}

/// Give a chromatogram's arrays types a writer can name. mzdata's mzML reader has a case for only
/// some PSI-MS array types, and none for the `flow rate array` (MS:1000820), `pressure array`
/// (MS:1000821) and `temperature array` (MS:1000822) that the export of an archive with Bruker
/// device traces writes: such an array comes back as `ArrayType::Unknown`, its cvParam left among
/// the array's parameters, and mzdata's mzML writer and the mzPeak writer both panic naming it (exit
/// 134, nothing written). A type mzdata knows the accession of (`ArrayType::from_accession`) becomes
/// the array's type, with that parameter's unit. Anything else is kept, with a warning, as a
/// non-standard data array named after the parameter, or `unknown array` without one; so is an array
/// whose type the chromatogram already holds, since the map is keyed by type and would lose one.
/// The reader's map holds one `Unknown` array at most.
fn readable_chromatogram_arrays(mut chrom: Chromatogram) -> Chromatogram {
    let Some(mut array) = chrom.arrays.byte_buffer_map.remove(&ArrayType::Unknown) else {
        return chrom;
    };
    let known = |p: &Param| {
        p.curie()
            .and_then(ArrayType::from_accession)
            .filter(|t| !matches!(t, ArrayType::Unknown | ArrayType::NonStandardDataArray { .. }))
    };
    let mut params: Vec<Param> = array.params.take().map(|p| *p).unwrap_or_default();
    let at = params.iter().position(|p| known(p).is_some()).or((!params.is_empty()).then_some(0));
    let stated = at.map(|i| params.remove(i));
    if let Some(p) = &stated {
        if array.unit == Unit::Unknown {
            array.unit = p.unit;
        }
    }
    let kind = stated.as_ref().and_then(known).filter(|t| !chrom.arrays.has_array(t));
    match kind {
        Some(t) => array.name = t,
        None => {
            let base = stated.map(|p| p.name).filter(|n| !n.is_empty()).unwrap_or_else(|| "unknown array".to_string());
            let mut name = base.clone();
            for k in 2.. {
                if !chrom.arrays.has_array(&ArrayType::nonstandard(&name)) {
                    break;
                }
                name = format!("{base} {k}");
            }
            log::warn!(
                "chromatogram {:?}: an array of a type mzdata cannot read ({base}) is kept as the non-standard data array {name:?}",
                chrom.id()
            );
            array.name = ArrayType::nonstandard(&name);
        }
    }
    array.params = (!params.is_empty()).then(|| Box::new(params));
    chrom.arrays.add(array);
    chrom
}

/// The chromatogram parameter (no accession) that states the unit of the source's `intensity array`
/// where the stored array cannot: its value is the unit's accession as the source states it
/// (`MS:1000814`). See [`unit_keeping_chromatogram_arrays`].
const INTENSITY_ARRAY_UNIT: &str = "intensity array unit";

/// The `transformations` entry of an archive in which a chromatogram's intensity is in the unit its
/// [`INTENSITY_ARRAY_UNIT`] parameter names, not in the `intensity` column's detector counts.
const INTENSITY_UNIT_AS_PARAMETER: &str = "mzml:chromatogram-intensity-unit-as-parameter";

/// Whether a chromatogram's intensity is in the unit its [`INTENSITY_ARRAY_UNIT`] parameter names.
fn intensity_unit_is_a_parameter(chrom: &Chromatogram) -> bool {
    chrom.arrays.has_array(&ArrayType::IntensityArray) && chrom.params().iter().any(|p| !p.is_controlled() && p.name == INTENSITY_ARRAY_UNIT)
}

/// Keep the unit of a chromatogram whose `intensity array` is not in detector counts. ProteoWizard
/// writes a device trace — a pump pressure in pascal or psi, a flow rate in µL/min, a column
/// temperature in °C, a solvent percentage, a UV absorbance — as an `intensity array` (MS:1000515)
/// carrying that unit. The chromatogram facet has ONE `intensity` column, declared in detector
/// counts, and mzdata's mzML writer states MS:1000131 for every intensity array whatever its unit:
/// the unit was gone from the archive and from both mzML exports (49 chromatograms of 12 corpus mzML
/// files; `Column Pressure (channel 1)` of ProteoWizard's ABI PressureTrace run read back as counts).
///
/// A value that is NOT an intensity is given the type the native Bruker lanes give the same traces
/// ([`bruker_traces`]): the pressure, flow rate or temperature array of a chromatogram of that type,
/// otherwise a non-standard data array named after the chromatogram — an array the writer stores as
/// that chromatogram's auxiliary array, in its own unit and data type, and that an mzML export states
/// with its unit. The values are untouched.
///
/// An intensity stays the `intensity array`: one in detector counts or stating no unit, as it is;
/// one in another intensity unit PSI-MS allows on the array (MS:1000814 counts per second,
/// MS:1000132 percent of base peak, MS:1000905 the same times 100), the array of an ion-current
/// chromatogram (TIC, base peak, SIC, SIM, SRM) whatever unit it states, and one whose replacement
/// type the chromatogram already holds, with the stated unit's accession as the chromatogram
/// parameter [`INTENSITY_ARRAY_UNIT`], which the archive and both exports carry. Moved like a
/// device trace, a TIC in counts per second had no intensity left in the archive or in either
/// export, and still counted as the source's TIC, so none was synthesized.
///
/// A unit mzdata has no `Unit` for reads as `Unit::Unknown`, like no unit at all;
/// [`chromatograms_by_index`] reads its accession back from the source and notes it as that same
/// parameter, which is taken here for the array's unit: such a trace is moved (its array then
/// states no unit, the parameter does), such an ion current stays.
///
/// `for_mzml` is the mzML writers' case. An archive (Draft 6) stores such an intensity in a column of
/// its unit ([`schema_sample_chromatogram`]; the vendored writer keys the chromatogram columns by
/// unit), declared in the array index, and needs no parameter; a parameter naming a unit mzdata knows,
/// on an array in counts or stating none — an mzML export's, read back — gives the array that unit
/// and is removed, so an archive → mzML → archive round trip stores the intensity in its unit again.
/// Through 0.18.0 the archive stored a counts-per-second TIC in the counts column, with the parameter.
fn unit_keeping_chromatogram_arrays(mut chrom: Chromatogram, for_mzml: bool) -> Chromatogram {
    let Some(mut array_unit) = chrom.arrays.get(&ArrayType::IntensityArray).map(|a| a.unit) else {
        return chrom;
    };
    let mut noted = chrom.params().iter().find(|p| !p.is_controlled() && p.name == INTENSITY_ARRAY_UNIT).map(|p| p.value.to_string());
    if let Some(unit) = noted.as_deref().map(Unit::from_accession).filter(|u| *u != Unit::Unknown) {
        if !for_mzml && matches!(array_unit, Unit::Unknown | Unit::DetectorCounts) {
            chrom.arrays.get_mut(&ArrayType::IntensityArray).expect("checked above").unit = unit;
            chrom.description_mut().params.retain(|p| p.is_controlled() || p.name != INTENSITY_ARRAY_UNIT);
            (array_unit, noted) = (unit, None);
        }
    }
    let (unit, stated) = match (array_unit, &noted) {
        (Unit::Unknown, Some(accession)) => (Unit::from_accession(accession), true),
        (unit, _) => (unit, unit != Unit::Unknown),
    };
    if !stated || unit == Unit::DetectorCounts {
        return chrom;
    }
    let kind = match chrom.chromatogram_type() {
        ChromatogramType::PressureChromatogram => ArrayType::PressureArray,
        ChromatogramType::FlowRateChromatogram => ArrayType::FlowRateArray,
        ChromatogramType::TemperatureChromatogram => ArrayType::TemperatureArray,
        _ => ArrayType::nonstandard(if chrom.id().is_empty() { "trace" } else { chrom.id() }),
    };
    let an_intensity = matches!(unit, Unit::CountsPerSecond | Unit::PercentBasePeak | Unit::PercentBasePeakTimes100)
        || matches!(
            chrom.chromatogram_type(),
            ChromatogramType::TotalIonCurrentChromatogram
                | ChromatogramType::BasePeakChromatogram
                | ChromatogramType::SelectedIonCurrentChromatogram
                | ChromatogramType::SelectedIonMonitoringChromatogram
                | ChromatogramType::SelectedReactionMonitoringChromatogram
        );
    if an_intensity || chrom.arrays.has_array(&kind) {
        // The array's unit is a unit mzdata knows here; an archive's column declares it.
        if for_mzml && noted.is_none() {
            let accession = unit.for_param().0.to_string();
            chrom.description_mut().add_param(Param::new_key_value(INTENSITY_ARRAY_UNIT, mzdata::params::Value::String(accession)));
        }
        return chrom;
    }
    if let Some(mut array) = chrom.arrays.byte_buffer_map.remove(&ArrayType::IntensityArray) {
        array.name = kind;
        chrom.arrays.add(array);
    }
    chrom
}

/// A chromatogram as the chromatogram facet's schema is sampled from it: its time array in minutes,
/// so the column declares the unit [`finish_chromatograms`] stores (sampled in ProteoWizard's
/// seconds, the column declared seconds over minutes), and no array but the time and the intensity.
/// Every other array — a pressure, flow-rate or temperature array, one [`readable_chromatogram_arrays`]
/// named, a non-standard data array — is then written as that chromatogram's auxiliary array in its
/// own unit and data type, under its own name: how the native Bruker lanes store the same device
/// traces, so an archive converted back from its mzML export stores them alike. Sampled, the arrays of
/// the first ten chromatograms became columns and those of every later one auxiliary arrays; a later
/// array of a type already a column was written into that column and read back in its unit; and a
/// non-standard column read back without its name, went out to mzML as a `non-standard data array`
/// with no value, and came back as a column named ''.
fn schema_sample_chromatogram(chrom: Chromatogram) -> Chromatogram {
    // First, so a device trace's `intensity array` in pascal does not become the `intensity` column.
    let mut chrom = unit_keeping_chromatogram_arrays(chrom, false);
    chrom.arrays.byte_buffer_map.retain(|t, _| matches!(t, ArrayType::TimeArray | ArrayType::IntensityArray));
    // An intensity in another unit than counts (a TIC in counts per second) is sampled in its unit
    // and gets a column of its own beside the detector-counts `intensity` the writer always has
    // (spec: intensity arrays of different units are separate arrays in the array index). Through
    // 0.18.0 it was sampled as counts and stored in the counts column. One of a unit mzdata has no
    // `Unit` for states none and samples as counts; its parameter names the unit.
    // A time array that cannot be read is sampled as it is; writing that chromatogram fails on it.
    let _ = chromatogram_time_to_minutes(&mut chrom.arrays);
    chrom
}

/// Sample the source's first ten chromatograms and ensure that the schema has a detector-counts
/// intensity column available for synthesized TIC/BPC. A source intensity in a different unit
/// gets its own column. Without any samples, the writer already uses its default counts column.
fn chromatogram_schema_samples(
    reader: &mut MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    read_path: &Path,
) -> impl Iterator<Item = Chromatogram> {
    let mut samples: Vec<Chromatogram> = chromatograms_by_index_noting(reader, read_path, false).take(10).map(schema_sample_chromatogram).collect();
    if !samples.is_empty() && !samples.iter().any(|c| {
        c.arrays.get(&ArrayType::IntensityArray).is_some_and(|a| a.unit == Unit::DetectorCounts)
    }) {
        let mut arrays = BinaryArrayMap::new();
        for (kind, unit) in [(ArrayType::TimeArray, Unit::Minute), (ArrayType::IntensityArray, Unit::DetectorCounts)] {
            let mut a = DataArray::wrap(&kind, BinaryDataArrayType::Float64, Vec::new());
            a.unit = unit;
            arrays.add(a);
        }
        samples.push(Chromatogram::new(ChromatogramDescription::default(), arrays));
    }
    samples.into_iter()
}

/// Pass a source's chromatograms through to an mzML — every one of them, its TIC and base-peak
/// chromatograms included, as they are — then the TIC and the base-peak chromatogram summed over the
/// MS1 spectra written so far ([`write_mzml_spectrum`]), `TIC` and `BPC`, in time order
/// ([`time_sorted_summary`]), each only when the source carries no chromatogram of that kind:
/// a LabSolutions export's pair per acquisition event and an archive's own pair reach the mzML, and
/// neither is doubled. The writer used to add its pair whenever a mass spectrum had been written and
/// the source's pair was dropped for it. A trace summed over no MS1 spectrum has no point and is not
/// written: nobody stated it, and through 0.17.0-rc.1 such a run got one summed over whatever it
/// held instead. Neither is one summed over spectra none of which states a start time
/// ([`summary_over_stated_times`]). A run left without any chromatogram has no `<chromatogramList>` (the writer prints
/// an empty one at close, which [`mzml_unstated::UnstatedTerms`] blanks, and
/// [`mzml_index::IndexFixes`] drops its index). Must be called after all spectra (the summaries are
/// what has been written; writer state too).
/// The writer puts `<chromatogramList count>` out with the first chromatogram, from a count it
/// starts at 2 (its own summary pair), so the count is set here first. Every array is given a type
/// the writer can name ([`readable_chromatogram_arrays`]), every typed chromatogram its type term, and
/// every array of length 0 an empty payload ([`empty_arrays_for_mzml`]): a chromatogram without a
/// point — an archive's empty TIC, one an `--rt` window empties — is one OpenMS reads.
fn write_source_chromatograms_mzml<W: std::io::Write, I: Iterator<Item = Chromatogram>>(
    w: &mut mzdata::io::mzml::MzMLWriter<W>,
    source: I,
) -> Result<()> {
    let mut kept: Vec<Chromatogram> = source
        .map(readable_chromatogram_arrays)
        // A device trace's unit, which the writer states for no `intensity array`.
        .map(|c| unit_keeping_chromatogram_arrays(c, true))
        // The placeholder row an archive written before audit #4 holds when it had no chromatogram.
        .filter(|c| !is_placeholder_chromatogram(c))
        .filter(|c| {
            // mzdata's writer `unwrap`s a chromatogram's time array, and this binary aborts on panic.
            let timed = c.arrays.has_array(&ArrayType::TimeArray);
            if !timed {
                log::warn!("chromatogram {:?} has no time array and is not written", c.id());
            }
            timed
        })
        .map(|mut c| {
            // mzML states a chromatogram's type only as a cvParam. mzdata's mzML reader moves that
            // cvParam into the typed field and its writer writes the parameters alone, so every
            // chromatogram of an mzML → mzML conversion lost its type term (tiny.pwiz's selected ion
            // current trace among them). Put it back unless a parameter still states a type.
            if !c.params().iter().any(|p| p.curie().and_then(ChromatogramType::from_curie).is_some()) {
                if let Some(p) = chromatogram_type_param(c.chromatogram_type()) {
                    c.description_mut().params.insert(0, p);
                }
            }
            // The polarity likewise: mzdata's reader takes `negative scan` / `positive scan` into the
            // typed field (an archive's `scan_polarity` column comes back there too) and its writer
            // writes no chromatogram's, so every SRM trace of `MRM Neg C5` (pwiz's Agilent test
            // file) lost its `negative scan` on both routes. Put it back after the type term.
            let polarity = match c.description().polarity {
                mzdata::spectrum::ScanPolarity::Positive => Some(("positive scan", curie!(MS:1000130))),
                mzdata::spectrum::ScanPolarity::Negative => Some(("negative scan", curie!(MS:1000129))),
                _ => None,
            };
            if let Some((name, accession)) = polarity {
                if !c.params().iter().any(|p| matches!(p.curie(), Some(curie!(MS:1000129)) | Some(curie!(MS:1000130)))) {
                    let at = usize::from(c.params().first().is_some_and(|p| p.curie().and_then(ChromatogramType::from_curie).is_some()));
                    c.description_mut().params.insert(at, Param::builder().name(name).curie(accession).build());
                }
            }
            c
        })
        .collect();
    // The writer's own summaries, the ones `write_summary_chromatograms` would add at close, for the
    // kinds the source lacks. One summed over no MS1 spectrum has no point and is not written: a
    // chromatogram-only file with its own TIC gains no empty base-peak trace, and a run of MS2
    // spectra alone, or of spectra that state `ms level` 0, no empty pair.
    let other_unit: Vec<&str> = kept.iter().filter(|c| intensity_unit_is_a_parameter(c)).map(|c| c.id()).collect();
    if let Some(first) = other_unit.first() {
        log::warn!(
            "{} chromatogram(s) ({first:?} first) state an intensity in another unit than detector counts, which the \
             mzML writer states for every intensity array; the unit is each one's userParam `{INTENSITY_ARRAY_UNIT}`",
            other_unit.len()
        );
    }
    let carried = |kind: ChromatogramType| kept.iter().any(|c| c.chromatogram_type() == kind);
    let mut ids: std::collections::HashSet<String> = kept.iter().map(|c| c.id().to_string()).collect();
    let mut summaries: Vec<Chromatogram> = [
        (ChromatogramType::TotalIonCurrentChromatogram, &w.tic_collector),
        (ChromatogramType::BasePeakChromatogram, &w.bic_collector),
    ]
    .into_iter()
    .filter(|(kind, _)| !carried(*kind))
    .filter_map(|(_, collector)| summary_over_stated_times(collector.to_chromatogram()))
    .map(time_sorted_summary)
    .filter(|c| c.arrays.get(&ArrayType::TimeArray).and_then(|t| t.data_len().ok()).unwrap_or(0) > 0)
    .map(|mut c| {
        // A summary's id must not be a kept chromatogram's ([`free_chromatogram_id`]).
        let id = free_chromatogram_id(c.id(), &ids);
        ids.insert(id.clone());
        c.description_mut().id = id;
        c
    })
    .collect();
    w.chromatogram_count = (kept.len() + summaries.len()) as u64;
    for chrom in kept.iter_mut().chain(&mut summaries) {
        let empty = empty_arrays_for_mzml(&mut chrom.arrays);
        with_empty_arrays_uncompressed(w, empty, |w| mzml_ascii::write_chromatogram(w, chrom))
            .map_err(|e| anyhow!("writing chromatogram {:?} to mzML: {e}", chrom.id()))?;
    }
    w.wrote_summaries = true;
    if !kept.is_empty() {
        log::info!(
            "chromatograms: {} from source, {} summed over the MS1 spectra ({})",
            kept.len(),
            summaries.len(),
            if summaries.is_empty() { "the source carries its own TIC and base-peak chromatograms".to_string() }
            else { summaries.iter().map(|c| c.id().to_string()).collect::<Vec<_>>().join(", ") }
        );
    }
    Ok(())
}

/// A chromatogram summed over the MS1 spectra written ([`write_mzml_spectrum`]), once the run is
/// complete: the point of a spectrum that states no start time carries NaN. When no point has a
/// time, nothing is written — nobody stated where any of them lies, every point would sit at time
/// 0, and a conversion to an archive synthesizes no pair for such a run either (`states_scan_times`:
/// the 1,196 pixels of the Thaliana imaging run, which state `ms level` 1 and no time), so the
/// direct export, the archive and the archive's export agree. When some spectra state a time, the
/// others sit at 0, as the archive stores them and as its synthesized pair has them.
fn summary_over_stated_times(mut chrom: Chromatogram) -> Option<Chromatogram> {
    let times = chrom.arrays.get(&ArrayType::TimeArray).and_then(|t| t.to_f64().ok().map(|t| t.to_vec()))?;
    if !times.iter().any(|t| t.is_nan()) {
        return Some(chrom);
    }
    if times.iter().all(|t| t.is_nan()) {
        log::info!(
            "no MS1 spectrum states a scan start time (MS:1000016): no {} chromatogram is summed (every point would sit at time 0)",
            if chrom.id() == "TIC" { "TIC" } else { "base-peak" }
        );
        return None;
    }
    let stated: Vec<u8> = times.iter().flat_map(|t| if t.is_nan() { 0.0 } else { *t }.to_le_bytes()).collect();
    let mut array = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, stated);
    array.unit = Unit::Minute;
    chrom.arrays.add(array);
    Some(chrom)
}

/// A summary chromatogram of the mzML writer, in time order. The writer appends a point per spectrum
/// in the order the spectra are written, so a run whose spectra are not in time order came out with
/// an unsorted time array (`tiny.pwiz.1.1`'s base-peak trace: 5.8905, 5.9905, 0.0, 0.7008 min), which
/// a chromatogram cannot have. The points are sorted by time, stably, each keeping its intensity.
/// The base-peak one is named `BPC`, as the one a conversion synthesizes into an archive is: mzdata
/// calls it `BIC`, so the two routes named the same trace differently.
fn time_sorted_summary(mut chrom: Chromatogram) -> Chromatogram {
    if chrom.id() == "BIC" {
        chrom.description_mut().id = "BPC".to_string();
    }
    if let Err(e) = chrom.arrays.sort_by_array(&ArrayType::TimeArray) {
        log::warn!("summary chromatogram {:?}: not sorted by time: {e}", chrom.id());
    }
    chrom
}

/// Run ProteoWizard `msconvert` for the output mzML (`--via-msconvert --to mzml`). It writes into a
/// fresh directory BESIDE the output, so the rename into place cannot cross a volume, and only the
/// file it wrote there is renamed onto `output`. It used to be handed the final path, with
/// `output.exists()` as the success check, so under `--force` a previous run's file passed for this
/// run's — which real msconvert produces for `-o x.mzML.gz`, a name it writes under another one.
fn msconvert_to_mzml(input: &Path, output: &Path, msconvert_path: Option<&Path>) -> Result<()> {
    // Beside the OUTPUT, so the rename into place cannot cross a volume.
    let outdir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = run_msconvert(input, outdir, msconvert_path)?;
    // msconvert's own `--gzip` would pick the file name again; compress what it wrote instead.
    let written = if has_gz_suffix(output) {
        let gz = tmp.dir.join("via_msconvert.mzML.gz");
        let compress = || -> io::Result<()> {
            let mut enc = flate2::write::GzEncoder::new(fs::File::create(&gz)?, flate2::Compression::default());
            io::copy(&mut fs::File::open(&tmp.file)?, &mut enc)?;
            enc.finish().map(drop)
        };
        compress().with_context(|| format!("gzip-compressing {}", tmp.file.display()))?;
        gz
    } else {
        tmp.file.clone()
    };
    TmpGuard::new(&written).finish(output)?;
    log::info!("wrote {}", output.display());
    Ok(())
}

/// Core conversion: mzdata reader → mzpeak_prototyping writer. Single-threaded for the MVP
/// (the reference uses a reader/writer thread pair — a later optimization, not a correctness
/// requirement). Mirrors the proven wiring in mzpeak_prototyping/examples/convert.rs.
/// True for a Bruker TSF `.d` (line spectra; mzdata can't read it, we use the timsrust-tsf path).
fn is_tsf_dir(input: &Path) -> bool {
    input.is_dir() && has_nonempty(input, "analysis.tsf") && !has_nonempty(input, "analysis.tdf")
}

/// True for a Bruker BAF `.d` (Q-TOF; peak arrays behind the baf2sql_c SDK).
#[cfg(any(windows, target_os = "linux"))]
fn is_baf_dir(input: &Path) -> bool {
    input.is_dir() && has_nonempty(input, "analysis.baf")
}

/// Sample m/z arrays across the run and try to fit a per-run integer TOF grid (`sqrt(m/z)=c0+c1·k`).
/// Returns the accepted fit (every sampled point within `tof_grid::ppm_tol()` — a bound, not an
/// exactness proof), or `None` if the data isn't on a flight-time lattice at all
/// (Orbitrap / QqQ-SRM / centroid-with-jitter). Reads up to 16 spectra spread over the run via random
/// access; the reader's normal iteration order is unaffected (callers re-`iter()` from the start).
fn try_fit_tof_grid<R>(reader: &mut R) -> Option<tof_grid::FitOutcome>
where
    R: SpectrumSource<CentroidPeak, DeconvolutedPeak, MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>>,
{
    let total = reader.len();
    if total == 0 {
        return None;
    }
    const N_SAMPLE: usize = 16;
    let step = (total / N_SAMPLE).max(1);
    let mut samples: Vec<Vec<f64>> = Vec::new();
    let mut idx = 0usize;
    while idx < total && samples.len() < N_SAMPLE {
        if let Some(spec) = reader.get_spectrum_by_index(idx) {
            // Ion-mobility frames carry a 3D layout the grid fit shouldn't span; skip them (the
            // mzML TOF-grid path targets ordinary profile/centroid SCIEX spectra).
            let mz: Option<Vec<f64>> = spec
                .arrays
                .as_ref()
                .filter(|a| !a.has_ion_mobility())
                .and_then(|a| a.mzs().ok())
                .map(|c| c.into_owned());
            if let Some(v) = mz {
                if v.len() >= 64 {
                    samples.push(v);
                }
            }
        }
        idx += step;
    }
    tof_grid::fit(&samples)
}

/// Convert an mzML reader to a TOF-grid mzPeak archive: every spectrum on the run-wide grid is
/// stored as a chunk-grid row (`MS:1003826`) under the exact `MS:1003825 [c0, c1, 1]` model —
/// integer indices `k`, readers reconstruct `m/z = (c0 + c1·k)²` — and an off-grid spectrum as a
/// raw row with its exact f64 m/z (`tof_grid_spectrum`). `read_path` is the file `reader` was
/// opened from, which differs from `input` for a gzipped source.
#[allow(clippy::too_many_arguments)]
fn convert_file_tof_grid(
    input: &Path,
    read_path: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    mut reader: MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    grid: tof_grid::TofGrid,
    images: &[PathBuf],
    sdrf: Option<&Path>,
    // A TDF read on timsrust's chord (`mzdata_tdf_needs_chord`): declared.
    tdf_chord: bool,
) -> Result<()> {
    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let handle = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;

    // Both facets in the reference implementation's chunk-grid layout. PER-SPECTRUM ROUTING by the
    // source's own representation is unchanged: profile spectra go to `spectra_data`, centroid
    // spectra to `spectra_peaks`. A spectrum that carries the model (`sqrt_grid_param`) is stored as
    // `mz_grid {MS:1003825, [c0, c1, 1], indices}`; one that does not (off-grid, kept exact f64) as a
    // raw `MS:1000576` chunk — upstream's own fallback. One chunk per spectrum (`GRID_CHUNK_TH`):
    // measured −7.5 … +6 % against the point layout, where 50-Th chunks cost +13 … +30 % (vendor
    // audit 2026-09-23).
    let grid_chunk = || Some(ChunkingStrategy::Grid { chunk_size: GRID_CHUNK_TH, grid: None });
    let mut builder = MzPeakWriterType::<fs::File>::builder()
        .buffer_size(buffer_spectra())
        .compression(Compression::ZSTD(level))
        .shuffle_mz(true)
        .chunked_encoding(grid_chunk())
        .peaks_chunked_encoding(grid_chunk())
        .add_grid_policies(exact_sqrt_grid_policy())
        .add_peak_grid_policies(exact_sqrt_grid_policy());
    builder = builder.sample_array_types_from_spectrum_source(&mut reader);
    builder = builder.sample_array_types_for_peaks_from_spectrum_source(&mut reader);
    // Derive the chromatogram schema (intensity/time dtypes) from the source chromatograms so the
    // facet matches what we write (the synthesized TIC/base-peak are f64 — sampling f64 source
    // chromatograms keeps the schema f64 and avoids an f32/f64 record-batch mismatch).
    builder = builder.sample_array_types_from_chromatograms(chromatogram_schema_samples(&mut reader, read_path));
    let mut writer = builder.try_build(handle, !keep_zero_runs())?;
    writer.copy_metadata_from(&reader);
    let mut source_refs = None;
    // An mzML hands each array over at its declared binary type; the fidelity block states them.
    let mut source_tally = fidelity::SourceTally::new(matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_)));
    if matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_)) {
        decode_pwiz_ids(&mut writer);
        let refs = mzml_refs::DanglingRefs::check(read_path, &mut writer);
        refs.preserve_vocabularies(writer.controlled_vocabularies_mut());
        source_refs = Some(refs);
    }
    add_processing_metadata(&mut writer);

    let mut ms1 = Ms1Chroms::default();
    let cap = max_spectra();
    let mut n = 0usize;
    let mut n_gridded = 0usize;
    let mut n_f64 = 0usize;
    // Spectra carrying a scan start time other than 0 (`states_scan_times`).
    let mut timed = 0usize;
    // The largest error the grid left on a gridded point: the tolerance is what a point had to
    // stay within, this is what the points did.
    let mut grid_error = fidelity::ObservedMzError::default();
    // A TDF through mzdata's reader: the points handed over per frame against `Frames.NumPeaks`,
    // as `convert_file` counts them.
    let mut tdf_points = tdf_frame_points(&reader, input);
    let mut ran_out = true;
    let mut thermo_windows = matches!(reader, MZReaderType::ThermoRaw(_))
        .then(|| thermo_isolation::UnstatedWidthGuard::open(read_path));
    for mut entry in reader.iter() {
        if cap.is_some_and(|m| n >= m) {
            if let Some(a) = tdf_points.as_mut() {
                source_tally.add_not_handed_over(a.finish(Some(entry.id())));
            }
            ran_out = false;
            break;
        }
        if let Some(g) = thermo_windows.as_mut() {
            g.apply(entry.description_mut());
        }
        if let Some(r) = source_refs.as_mut() {
            r.check_spectrum(entry.description_mut());
            r.spectrum_processing(&mut entry);
        }
        timed += usize::from(entry.description().acquisition.scans.iter().any(|sc| sc.start_time != 0.0));
        // The source's points, before the grid route re-shapes the arrays. What the route hands
        // the writer carries no peak set, so the intensities are counted below, by route.
        let counted = source_tally.observe_points(&entry);
        if let Some(a) = tdf_points.as_mut() {
            source_tally.add_not_handed_over(a.observe(entry.id(), counted));
        }
        let spec = match tof_grid_spectrum(&entry, &grid)? {
            TofRoute::Gridded(s) => {
                n_gridded += 1;
                // What the accepted grid left of this spectrum: the m/z it stores against the m/z
                // read, point for point, and the intensities the grid row's float32 does not hold.
                if let (Some(source), Some(stored)) = (entry.arrays.as_ref(), s.arrays.as_ref()) {
                    if let (Ok(source), Ok(stored)) = (source.mzs(), stored.mzs()) {
                        grid_error.observe(&source, &stored);
                    }
                    source_tally.add_intensity_rounded(fidelity::f32_cast_changes(source));
                }
                s
            }
            TofRoute::F64(s) => {
                n_f64 += 1;
                // The source arrays as they are: the writer casts them to its columns' types.
                if let Some(arrays) = s.arrays.as_ref() {
                    source_tally.add_intensities_taken(arrays);
                }
                s
            }
        };
        if synth_chroms {
            ms1.observe(&spec);
        }
        writer.write_spectrum(&spec)?;
        n += 1;
    }
    log::info!(
        "TOF-grid wrote {n} spectra: {n_gridded} gridded (tof_index), {n_f64} kept f64 m/z; largest grid error {:.3e} ppm",
        grid_error.max_rel_ppm
    );
    if let (true, Some(a)) = (ran_out, tdf_points.as_mut()) {
        source_tally.add_not_handed_over(a.finish(None));
    }
    let out_of_window = tdf_points.as_ref().and_then(bruker_native::FramePointAccount::warning);
    if let Some(msg) = &out_of_window {
        log::warn!("{msg}; declared as {}", bruker_native::OUT_OF_WINDOW_DROPPED);
    }
    if let Some(g) = &thermo_windows {
        g.report();
    }
    assert_source_complete_tmp(input, n, cap, &tmp)?;
    // No TIC or base-peak chromatogram for an mzML that states no scan start time, as on the
    // standard lane.
    let time_stated = states_scan_times(input, read_path, source_refs.is_some(), timed);
    let read = std::cell::Cell::new(0usize);
    let source = chromatograms_by_index(&mut reader, read_path).map(|mut chrom| {
        read.set(read.get() + 1);
        if let Some(refs) = source_refs.as_mut() {
            refs.chromatogram_processing(&mut chrom);
        }
        chrom
    });
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, source, synth_chroms && time_stated)?;
    warn_unread_chromatograms(input, read_path, read.get());
    if let Some(r) = &source_refs {
        r.restore_scan_configurations(&mut writer);
    }
    let acquisition_block = fixup_run_metadata(&mut writer, input)
        .or_else(|| mzml_start_time(&mut writer, source_refs.as_ref().and_then(|r| r.start_time_stamp()), reader_format(&reader)));
    let mut applied = base_transformations(&writer);
    applied.extend(chromatogram_transforms);
    if out_of_window.is_some() {
        declare(&mut applied, bruker_native::OUT_OF_WINDOW_DROPPED);
    }
    // The lane's fidelity block; with a gridded spectrum, the error the grid left beside it.
    let mut lane_fidelity = source_tally.block();
    if n_gridded > 0 {
        let entry = format!("tof-grid:{}ppm", tof_grid::ppm_tol());
        lane_fidelity = fidelity::with_observed(lane_fidelity, &entry, grid_error);
        applied.push(entry);
    }
    applied.extend(thermo_window_transformation(thermo_windows.as_ref()));
    if tdf_chord {
        declare(&mut applied, TDF_CHORD_TRANSFORMATION);
    }
    if let Some(r) = &source_refs {
        r.warn(input);
        applied.extend(r.transformation().map(str::to_string));
    }
    // No `tof_calibration` block since the chunk-grid layout: the model rides on every grid row.
    let index_blocks: Vec<(String, serde_json::Value)> = std::iter::empty::<(String, serde_json::Value)>()
        .chain(partial_marker(input, cap, n))
        .chain(acquisition_block)
        .chain(std::iter::once(transformations_block(&applied)))
        .chain(std::iter::once(lane_fidelity))
        .collect();
    finish_archive(writer, tmp_guard, output, input, vendor, Some(AuxInputs { images, sdrf }), &index_blocks)
}

/// Chunk width for grid-encoded facets whose model is per spectrum: one chunk per spectrum.
/// Measured −7.5 … +6 % against the 0.13 point layout on the sqrt grids, where the reference
/// implementation's 50-Th default costs +13 … +30 % (vendor audit 2026-09-23).
const GRID_CHUNK_TH: f64 = 1.0e6;
/// Chunk width of a peaks facet under the reference implementation's FITTED linear grid: its default.
const GRID_PEAK_CHUNK_TH: f64 = 50.0;
/// Acceptance bound of that fitted grid, in Da (the reference implementation's own default). The fit
/// spreads a spectrum's padded m/z range over 2³² slots, so the error is ≤ span/2³³ — 2e-7 Da on a
/// 1,500-Th spectrum — and the bound is never reached on real lists; it is what the archive declares.
const GRID_FIT_TOL_DA: f64 = 1e-6;
/// The `transformations` entry of a peaks facet on the fitted grid (the bound spelled out).
const GRID_FIT_TRANSFORMATION: &str = "grid-fit:1e-6Da";
/// The `transformations` entry of a TDF whose m/z came from timsrust's two-point chord through
/// mzdata instead of its `MzCalibration` model (`mzdata_tdf_needs_chord`).
const TDF_CHORD_TRANSFORMATION: &str = bruker_native::CHORD;

/// A TDF read through mzdata whose `MzCalibration` holds a row of a model type other than 1:
/// switch mzdata's per-frame m/z model off (timsrust's chord instead) and say so, with `declared`
/// saying where the lane records it. mzdata 0.67.1 reads every row as ModelType 1, which turns a
/// ModelType-2 row's `C3`/`C4` (copies of `C0`/`C2`) into a cubic term and a shift and puts every
/// m/z an order of magnitude low. `true` when switched.
fn mzdata_tdf_needs_chord(
    reader: &mut MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    input: &Path,
    declared: &str,
) -> bool {
    let MZReaderType::BrukerTDF(tdf) = reader else { return false };
    let path = if input.is_dir() { input.join("analysis.tdf") } else { input.to_path_buf() };
    let types: Vec<i64> = match bruker_native::read_mz_calibration_rows(&path) {
        Ok(rows) => rows.values().map(|r| r.model_type).filter(|t| *t != 1).collect(),
        Err(_) => return false,
    };
    if types.is_empty() {
        return false;
    }
    log::warn!(
        "{}: MzCalibration ModelType {:?}, which mzdata reads as ModelType 1 (wrong m/z); reading m/z on \
         timsrust's two-point chord instead ({declared}). The default ims-compact lane stores this \
         file exactly up to the declared calibrant correction.",
        input.display(),
        types
    );
    tdf.use_custom_mz_calibration(false);
    true
}

/// The writer's m/z grid policy for lanes that attach an EXACT model to the array
/// ([`sqrt_grid_param`]): tolerance 0 means a fitted grid is never accepted, so a spectrum without a
/// model is stored raw (lossless) rather than snapped to an approximation.
fn exact_sqrt_grid_policy() -> mzpeak_prototyping::grid::GridPolicyTable {
    use mzpeak_prototyping::grid::GridPolicy;
    std::iter::once((
        ArrayType::MZArray,
        GridPolicy::quadratic(ArrayType::MZArray, Some(mzpeaks::Tolerance::Da(0.0))),
    ))
    .collect()
}

/// PSI-MS `MS:1003825` "square root grid interpolation" as mzdata represents it on an array:
/// `[intercept, slope, scale]`, `m/z = ((c0 + c1·k)²) / scale`. The reference implementation reads
/// it with `SquareRootLinearGrid::from_param` (parameter order verified against mzdata 0.67.1
/// `basic_mz_parameters`, 2026-09-23).
fn sqrt_grid_param(c0: f64, c1: f64) -> mzdata::Param {
    mzdata::Param::builder()
        .curie(mzdata::curie!(MS:1003825))
        .name("square root grid interpolation")
        .value(mzdata::params::Value::List(Box::new([c0, c1, 1.0].map(mzdata::params::Value::Float))))
        .unit(Unit::MZ)
        .build()
}

/// The reference implementation's own FITTED linear grid, for centroid lists that sit on a
/// fixed-point lattice (Shimadzu `MassHigh` at 1e-9 Da and the LabSolutions mzML export of it):
/// `LinearGrid::fit` per spectrum, accepted only while every value rebuilds within
/// [`GRID_FIT_TOL_DA`]; a spectrum that does not fit is stored raw. This replaced the 0.9–0.13 Int64
/// point lattice (vendoring exit, item 1): that lattice is the one representation the chunk grid
/// cannot hold exactly (2³² steps of 1e-9 Da is 4.29 Th per chunk), and the fit is what upstream's
/// `--peak-encoding grid` writes — within 0.004 ppm of the vendor value, −10.6 % on DIA_Hela_20ng.
fn lattice_fit_grid_policy() -> mzpeak_prototyping::grid::GridPolicyTable {
    use mzpeak_prototyping::grid::GridPolicy;
    std::iter::once((
        ArrayType::MZArray,
        GridPolicy::linear(ArrayType::MZArray, Some(mzpeaks::Tolerance::Da(GRID_FIT_TOL_DA))),
    ))
    .collect()
}

/// A spectrum on the sqrt grid `m/z = (c0 + c1·k)²`, as the chunk-grid layout stores it: the GRID
/// VALUES as f64 m/z — what a 0.13 reader reconstructed from its `tof_index` column — with the model
/// riding on the m/z array as a Param (`MS:1003825 [c0, c1, 1]`, mzdata's own convention). The
/// writer's grid policy turns each spectrum back into integer indices through upstream's
/// `SquareRootLinearGrid`; that inversion is exact (`round((√mz − c0)/c1) == k` on every point,
/// measured 2026-09-23 on Blind/HEK), so the facet holds the same integers the point layout did.
///
/// A run-wide grid is anchored at `c0²` (index 0); points below that m/z have NEGATIVE indices,
/// which the reference implementation's `to_index` clamps to 0 without a word (mzdata `clamp_u32`)
/// — on this converter's SWATH fixture that silently moved the three lowest points of 20 of 201
/// spectra to 57.076 Th. Such a spectrum gets its own anchor: `c0' = c0 + c1·k_min` and indices
/// relative to `k_min`. Same grid, different rounding, so the stored values are the re-anchored
/// model's — they differ from the run-wide formula by at most an ulp (≤ 7e-10 ppm on Agilent
/// FM_01_Pos), and the archive stays self-consistent: every value is its row's model at its index.
///
/// Returns the arrays and the reconstructed m/z (for the summary terms).
fn sqrt_grid_arrays(c0: f64, c1: f64, k: &[i32], intensity: &[f32]) -> Result<(BinaryArrayMap, Vec<f64>)> {
    let (c0, k_shift) = match k.first() {
        Some(&k_min) if k_min < 0 => (c0 + c1 * k_min as f64, k_min),
        _ => (c0, 0),
    };
    let recon: Vec<f64> = k
        .iter()
        .map(|&k| {
            let r = c0 + c1 * (k - k_shift) as f64;
            r * r
        })
        .collect();
    let mut out = BinaryArrayMap::new();
    let mut mz_da = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
    mz_da.update_buffer(recon.as_slice()).map_err(|e| anyhow::anyhow!("encoding m/z: {e}"))?;
    mz_da.unit = Unit::MZ;
    // The model rides on the m/z DataArray itself: `GridPolicy::find_grid_model_param` looks there.
    mz_da.add_param(sqrt_grid_param(c0, c1));
    out.add(mz_da);
    let mut int_da = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
    int_da.update_buffer(intensity).map_err(|e| anyhow::anyhow!("encoding intensity: {e}"))?;
    int_da.unit = Unit::DetectorCounts;
    out.add(int_da);
    Ok((out, recon))
}

enum TofRoute {
    /// Every point reconstructed from the run-wide grid within tolerance: the spectrum carries the
    /// grid values with the model attached (`sqrt_grid_arrays`).
    Gridded(MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>),
    /// At least one point is off-lattice (MS2, sparse, off-lattice): the spectrum is kept verbatim
    /// with EXACT f64 m/z.
    F64(MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>),
}

/// Set the observed-m/z CV terms (MS:1000528 lowest, MS:1000527 highest) on a spectrum
/// description, from a reconstructed/source m/z min and max. Grid and ims-compact outputs
/// store integer `tof_index`/`tof` rather than m/z, so without this the viewer reports
/// "m/z 0–0". These terms mean *observed* m/z (NOT the scan window). If the description
/// already carries either term, it is left untouched (don't duplicate).
fn set_observed_mz_range(descr: &mut mzdata::spectrum::SpectrumDescription, mz_min: f64, mz_max: f64) {
    if !descr.params().iter().any(|p| p.curie() == Some(curie!(MS:1000528))) {
        descr.add_param(
            Param::builder()
                .name("lowest observed m/z")
                .curie(curie!(MS:1000528))
                .value(mz_min)
                .unit(Unit::MZ)
                .build(),
        );
    }
    if !descr.params().iter().any(|p| p.curie() == Some(curie!(MS:1000527))) {
        descr.add_param(
            Param::builder()
                .name("highest observed m/z")
                .curie(curie!(MS:1000527))
                .value(mz_max)
                .unit(Unit::MZ)
                .build(),
        );
    }
}

/// TIC and base peak over an intensity slice, with m/z supplied lazily per point.
///
/// Returns `(tic, Some((base_peak_mz, base_peak_intensity)))`, or `(tic, None)` when the spectrum
/// carries no positive intensity at all (empty, or an all-zero trace) — a spectrum with nothing in
/// it has no base peak, and inventing one at m/z 0 is worse than leaving the term absent.
///
/// `mz_at(i)` is only called for points that can still win, so a caller reconstructing m/z from an
/// integer axis (`m/z = (c0 + c1·tof)²`) pays for the model only on the running maximum. Ties in
/// intensity resolve to the LOWEST m/z, which does NOT fall out of a first-wins scan: the ims
/// lanes emit points grouped by mobility scan, so the array is not globally m/z-ascending.
///
/// TIE RULE, stated because it is observable in the archive: mzdata's own `fetch_summaries` breaks
/// an intensity tie first-in-array, this breaks it at the lowest m/z. On an m/z-ascending source
/// array (the mzML and SCIEX grid lanes) the two rules coincide, so a gridded archive and the same
/// file converted without the grid agree exactly. On the ims lanes, where the points are grouped by
/// mobility scan, first-in-array would be an arbitrary pick among equal maxima and lowest-m/z is
/// the reproducible one. A tied spectrum can therefore report a different `base_peak_mz` than a
/// first-wins reader would — at the same `base_peak_intensity`.
///
/// A point is only eligible to be the base peak if its m/z is finite AND positive: the Agilent
/// reconstruction can hand back a non-positive m/z for a bin outside the calibration's usable
/// range, and the writer discards a non-positive MS:1000504 anyway (which would silently drop the
/// base peak entirely rather than move it to the next-best point). Such points still count towards
/// the TIC — their intensity was measured, only their m/z is unusable.
///
/// The TIC accumulates in f64 (mzdata sums the f32 array in f32); the column is Float32 either way,
/// so this only removes accumulation error, it does not shift the value.
fn summarize_points<I, F>(intensities: I, mut mz_at: F) -> (f64, Option<(f64, f32)>)
where
    I: IntoIterator<Item = f32>,
    F: FnMut(usize) -> f64,
{
    let mut tic = 0.0f64;
    let mut best: Option<(f64, f32)> = None;
    for (i, inten) in intensities.into_iter().enumerate() {
        if !inten.is_finite() {
            continue;
        }
        tic += inten as f64;
        if inten <= 0.0 {
            continue;
        }
        match best {
            // Cannot beat the running maximum: skip the m/z reconstruction entirely.
            Some((_, bint)) if inten < bint => {}
            Some((bmz, bint)) => {
                let mz = mz_at(i);
                if mz.is_finite() && mz > 0.0 && (inten > bint || mz < bmz) {
                    best = Some((mz, inten));
                }
            }
            None => {
                let mz = mz_at(i);
                if mz.is_finite() && mz > 0.0 {
                    best = Some((mz, inten));
                }
            }
        }
    }
    (tic, best)
}

/// Drop every instance of the given CV terms from a description.
fn drop_params(descr: &mut mzdata::spectrum::SpectrumDescription, curies: &[mzdata::params::CURIE]) {
    descr
        .params_mut()
        .retain(|p| p.curie().is_none_or(|c| !curies.contains(&c)));
}

/// Write the summary CV terms — MS:1000285 total ion current, MS:1000504 base peak m/z,
/// MS:1000505 base peak intensity — onto a spectrum description, REPLACING any the source already
/// stated.
///
/// Replacing (rather than deferring) is what keeps a gridded archive agreeing with the same input
/// converted without the grid. mzdata derives these columns from the data and masks the source's
/// own terms out, so the non-grid lane writes `sum(intensity)`; an mzML that declares a
/// profile-mode `MS:1000285` (SCIEX `swath.api-sample-centroid.mzML` says 1.184903e6 where its own
/// centroid points sum to 272,543) would otherwise make the gridded column disagree with the
/// non-gridded one by 4x. The column must describe the points in the archive.
///
/// `base` of `None` means "no positive intensity in this spectrum": the TIC term is still written
/// (0 is the truth there), but NO base-peak terms are — and any the source stated are removed, so
/// an all-zero spectrum cannot end up claiming a peak it does not contain.
fn set_spectrum_summary_params(
    descr: &mut mzdata::spectrum::SpectrumDescription,
    tic: f64,
    base: Option<(f64, f32)>,
) {
    drop_params(descr, &[curie!(MS:1000285), curie!(MS:1000504), curie!(MS:1000505)]);
    descr.add_param(
        Param::builder()
            .name("total ion current")
            .curie(curie!(MS:1000285))
            .value(tic)
            .unit(Unit::DetectorCounts)
            .build(),
    );
    if let Some((mz, inten)) = base {
        descr.add_param(
            Param::builder()
                .name("base peak m/z")
                .curie(curie!(MS:1000504))
                .value(mz)
                .unit(Unit::MZ)
                .build(),
        );
        descr.add_param(
            Param::builder()
                .name("base peak intensity")
                .curie(curie!(MS:1000505))
                .value(inten as f64)
                .unit(Unit::DetectorCounts)
                .build(),
        );
    }
}

/// THE grid-route summary helper: every route that REPLACES a spectrum's f64 m/z array with an
/// integer axis (`tof_index` / `tof`) must call this with the (m/z, intensity) pairs it is about to
/// discard, BEFORE discarding them.
///
/// Why: mzdata derives the per-spectrum summaries from the m/z + intensity arrays, and a
/// `BinaryArrayMap` holding an integer axis + intensity but NO `MZArray` folds to
/// `tic = 0, base peak = (0, 0), m/z range = (0, 0)` — so the writer shipped
/// `total_ion_current = 0`, `base_peak_* = 0`/null and NULL observed-m/z bounds on every gridded
/// spectrum (13,200/13,200 on a Shimadzu run, 1,502/1,502 on an Agilent one). The peak DATA was
/// always intact; only these summary columns were wrong.
///
/// Pass the points ACTUALLY STORED, not the source array — in BOTH senses:
///
///  * the same SET of points: a route that trims (e.g. the Shimadzu profile route fits the grid on
///    the signal span and drops the zero-intensity pad at the scan window bounds) must summarize
///    the same slice it writes;
///  * at the same COORDINATES: `mzs` must be the m/z a reader RECONSTRUCTS from the integer axis
///    (`grid.mz(k)`), not the source f64 the fit consumed. Where the fit is bounded-lossy — the
///    mzML/SCIEX TOF grids accept a point within `tof_grid::ppm_tol()` — those differ, and passing
///    the source values makes the archive contradict itself: `20240826_RNAseB_…_MRM_03.mzpeak`
///    spectrum 7313 states `base_peak_mz = 519.1402875577935` while its stored `tof_index`
///    reconstructs to `519.1426532537401` (4.6 ppm), so NO point in the archive sits at the m/z the
///    metadata names, and `lowest/highest_observed_mz` bound a range the data leaves by 4.7 ppm.
///    The summary describes the archive; the source m/z is gone once the grid replaces it.
///
/// The Shimadzu CENTROID lattice route is deliberately NOT a caller: it returns the spectrum
/// unchanged and hands the lattice arrays to the writer separately, so its peak list still yields
/// correct summaries. Only routes that replace the arrays need this.
fn set_gridded_spectrum_summary(
    descr: &mut mzdata::spectrum::SpectrumDescription,
    mzs: &[f64],
    intensities: &[f32],
) {
    // Misaligned input is a bug in the caller, not something to summarize half of. Silently
    // truncating to the shorter array would state an authoritative-looking TIC over a subset — and
    // an empty m/z array (a decode that failed upstream) would DELETE the source's own terms and
    // write `total_ion_current = 0` in their place, which is strictly worse than not touching the
    // description at all. Leave it untouched and say so.
    if mzs.len() != intensities.len() {
        log::warn!(
            "gridded spectrum summary skipped: {} m/z values vs {} intensities",
            mzs.len(),
            intensities.len()
        );
        debug_assert_eq!(mzs.len(), intensities.len(), "gridded summary input misaligned");
        return;
    }
    let n = mzs.len();
    let (tic, base) = summarize_points(intensities[..n].iter().copied(), |i| mzs[i]);
    set_spectrum_summary_params(descr, tic, base);
    if let Some((lo, hi)) = mz_min_max(&mzs[..n]) {
        // Same reason as the summary terms: the range must describe the points STORED, so a
        // source-stated range (a padded scan window, say) is replaced rather than deferred to.
        drop_params(descr, &[curie!(MS:1000528), curie!(MS:1000527)]);
        set_observed_mz_range(descr, lo, hi);
    }
}

/// Min/max over an m/z slice, guarding empty and unsorted input. Returns `None` if empty.
/// Non-finite and non-positive values are skipped: the writer requires a finite positive
/// MS:1000528/MS:1000527 and would drop the term rather than record "m/z ≤ 0 was observed".
fn mz_min_max(mzs: &[f64]) -> Option<(f64, f64)> {
    let mut it = mzs.iter().copied().filter(|v| v.is_finite() && *v > 0.0);
    let first = it.next()?;
    let (mut lo, mut hi) = (first, first);
    for v in it {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    Some((lo, hi))
}

/// Refuse a spectrum whose m/z and intensity arrays are not the same length.
///
/// The m/z↔intensity pairing is THE invariant of a spectrum: point `i` of one array belongs to
/// point `i` of the other. Every consumer of a decoded pair here used to walk them with `zip`,
/// which stops at the shorter array and returns success — so a source that hands back 2 m/z and 1
/// intensity yields a one-point spectrum, and the reverse silently discards an intensity. Nothing
/// downstream can detect that: the archive is structurally valid, the counts agree with each other,
/// and the missing signal simply is not there. The vendor shims have the same shape one layer out
/// (they clamp to `Math.Min`), which is exactly the hostile-response path this guards.
///
/// A length disagreement means the decode is broken, not that the shorter array is the truth, so
/// this is an error and not a warning: the caller has not renamed its temp file yet, and refusing
/// to write is the only outcome that cannot be mistaken for a good conversion.
fn require_aligned_arrays(what: &str, index: usize, n_mz: usize, n_intensity: usize) -> Result<()> {
    if n_mz != n_intensity {
        bail!(
            "{what} spectrum {index}: m/z array has {n_mz} values but the intensity array has \
             {n_intensity}. The two describe the same points and must be the same length; \
             truncating to the shorter one would silently drop signal. Refusing to convert."
        );
    }
    Ok(())
}

/// Refuse an mzML/imzML spectrum whose m/z or intensity array holds bytes but states no data type
/// the reader knows: mzdata leaves `Unknown` on a `<binaryDataArray>` naming none of `MS:1000519`,
/// `521`, `522`, `523` (an imzML typing it with an imaging-vocabulary term other than the obsolete
/// `IMS:1000141/142`, which [`replace_obsolete_integer_terms`] reads as the PSI-MS ones). Nothing
/// can decode such an array, and the writer has no column for it: a profile spectrum failed in the
/// zero-run mask and a centroid one PANICKED ("A column was not visited: intensity_unknown_dc",
/// exit 134, the reader's temp copies left behind), as did mzdata's mzML writer on the export lane.
/// An array without bytes passes — an empty spectrum that states no type converted before and
/// still does.
fn require_typed_arrays(entry: &MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>) -> Result<()> {
    let Some(arrays) = entry.arrays.as_ref() else { return Ok(()) };
    for (array, name) in [(ArrayType::MZArray, "m/z"), (ArrayType::IntensityArray, "intensity")] {
        if arrays.get(&array).is_some_and(|a| a.dtype == BinaryDataArrayType::Unknown && !a.data.is_empty()) {
            bail!(
                "spectrum {} ({}): the {name} array states no data type the reader knows (MS:1000519 \
                 32-bit integer, MS:1000521 32-bit float, MS:1000522 64-bit integer, MS:1000523 64-bit \
                 float; of the imaging vocabulary's own type terms only the obsolete IMS:1000141/142 \
                 are read, as the integer ones), so its bytes cannot be decoded. Refusing to convert.",
                entry.description().index,
                entry.description().id
            );
        }
    }
    Ok(())
}

/// Decide and build the representation for one spectrum (PER-SPECTRUM, not all-or-nothing).
///
/// Try to map every f64 m/z to a grid `tof_index` that reconstructs within `PPM_TOL`. If ALL points
/// pass, return [`TofRoute::Gridded`] — the spectrum carrying `tof_index` in place of m/z
/// (`m/z = (c0 + c1·tof_index)²` on read). If ANY point is off-grid, return [`TofRoute::F64`] — the
/// original spectrum, unchanged, with exact f64 m/z. Either way the spectrum keeps the representation
/// its source stated, and the writer files it by that: profile → `spectra_data`, centroid →
/// `spectra_peaks`, both facets declaring `tof_index` beside an f64 `mz`. A reader tells a gridded row
/// from an f64 one by which of the two columns is non-null. This replaces the former whole-run fallback.
///
/// (This paragraph documented no function at all until now: a later insertion stranded it above
/// `set_observed_mz_range`, whose own rustdoc therefore opened with a paragraph about TOF routing.)
fn tof_grid_spectrum(
    entry: &MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>,
    grid: &tof_grid::TofGrid,
) -> Result<TofRoute> {
    let arrays = entry
        .arrays
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("spectrum {} has no arrays", entry.description().index))?;
    let mzs = arrays.mzs().map_err(|e| anyhow::anyhow!("reading m/z: {e}"))?;
    let intens = arrays.intensities().map_err(|e| anyhow::anyhow!("reading intensity: {e}"))?;
    // The `zip` below stops at the shorter array; an unequal pair must fail, not truncate.
    require_aligned_arrays("TOF-grid", entry.description().index, mzs.len(), intens.len())?;

    let mut tof: Vec<i32> = Vec::with_capacity(mzs.len());
    let mut intensity: Vec<f32> = Vec::with_capacity(mzs.len());
    let mut all_on_grid = true;
    for (&mz, &inten) in mzs.iter().zip(intens.iter()) {
        // The run-wide grid was fit on SAMPLED spectra; a point in a non-sampled spectrum could be
        // off the lattice. Verify EVERY point reconstructs within tolerance — otherwise storing
        // `tof_index` would corrupt m/z silently. On ANY miss, this spectrum is routed to f64 m/z
        // instead (per-spectrum), so the off-lattice MS2 / sparse spectra stay exact while the dense
        // MS1 profile (99%+ of the data) still grids.
        match grid.tof_index(mz) {
            Some(k) if (grid.mz(k) - mz).abs() <= mz * tof_grid::ppm_tol() * 1e-6 => tof.push(k),
            _ => {
                all_on_grid = false;
                break;
            }
        }
        intensity.push(inten);
    }

    if !all_on_grid {
        // Keep the source spectrum verbatim (exact f64 m/z, original signal continuity). The writer
        // routes its RawData+Profile arrays to `write_spectrum_binary_array_map` → `spectra_data`.
        let mut descr = entry.description().clone();
        // Observed-m/z range from the source f64 m/z array (this route keeps the f64 m/z, but the
        // CV terms may still be absent on the source description).
        if let Some((lo, hi)) = mz_min_max(&mzs) {
            set_observed_mz_range(&mut descr, lo, hi);
        }
        // Representation preserved here too: a Profile spectrum keeps its f64 m/z in `spectra_data`,
        // a Centroid one in the peaks facet, each as a raw (`MS:1000576`) chunk row. Until 0.10.1
        // this route forced Profile, mislabelling an off-grid centroid spectrum the other way.
        return Ok(TofRoute::F64(MultiLayerSpectrum::new(descr, entry.arrays.clone(), None, None)));
    }

    let (out, recon) = sqrt_grid_arrays(grid.c0, grid.c1, &tof, &intensity)?;

    // No blanket MS:1000294 "mass spectrum" here (or on any other route since 0.9.13): mzdata's
    // `spectrum_type()` returns the first matching term, and the writer infers MS:1000579/580 from
    // ms_level ONLY when it returns nothing — so the generic parent shadowed the MS1/MSn child on
    // every row of the affected archives.
    let mut descr = entry.description().clone();
    // Summary terms (TIC, base peak, observed-m/z range) from the RECONSTRUCTED m/z — the grid
    // values the archive stores — not the source f64 the fit consumed. Same points, but the grid
    // is accepted at a ppm tolerance, so the two coordinate sets differ by up to that bound;
    // stating the source values would name m/z that the archive does not contain.
    set_gridded_spectrum_summary(&mut descr, &recon, &intensity);
    // `signal_continuity` stays what the source said. The writer routes a Profile spectrum's raw
    // arrays to `spectra_data` and a Centroid one's to `spectra_peaks`, and both facets are grid
    // chunk facets, so the representation is no longer a routing knob — until 0.10.1 this line
    // forced Centroid to reach the one facet that knew the axis, and every gridded profile spectrum
    // was labelled a centroid spectrum with `number_of_peaks` set (M6).
    Ok(TofRoute::Gridded(MultiLayerSpectrum::new(descr, Some(out), None, None)))
}

/// FILE-DIRECT Agilent Q-TOF profile converter: read the integer flight-time grid straight from
/// `AcqData/MSProfile.bin` (pure Rust, no MHDAC) and write it the way `convert_file_tof_grid` does
/// (in `spectra_data`: it is profile data) — the bare quadratic grid values with each scan's own
/// `MS:1003825` model (Agilent calibration drifts per scan). The vendor's polynomial refinement
/// (up to ~7.5 ppm) is not a sqrt grid: it rides verbatim in the `agilent_calibration` index block,
/// selected per spectrum by `agilent_calibration_id`, for a reader that wants MassHunter's m/z.
/// Diagnostic: decode the whole Agilent profile run with the pure-Rust reader and print one CSV row
/// per selected scan (`sum,nnz,first_k,first_v,last_k,last_v,maxv` + grid c0/c1) for byte-exact
/// validation against `rainbow`. Also reports the run-wide max reconstruction ppm vs the
/// polynomial-refined MassHunter m/z.
fn dump_agilent_profile(input: &Path) -> Result<()> {
    let mut reader = agilent_profile::AgilentProfileReader::open(input)?;
    println!("idx,ms_level,scan_time,nnz,sum,first_k,first_v,last_k,last_v,maxv,c0,c1,max_ppm");
    let mut global_max_ppm = 0.0f64;
    while let Some(ps) = reader.next_spectrum()? {
        let sum: u64 = ps.intensity.iter().map(|&v| v as u64).sum();
        let maxv = ps.intensity.iter().copied().max().unwrap_or(0);
        let (fk, fv) = (ps.tof_index[0], ps.intensity[0]);
        let (lk, lv) = (*ps.tof_index.last().unwrap(), *ps.intensity.last().unwrap());
        // per-spectrum max ppm vs refined m/z
        let mut max_ppm = 0.0f64;
        if let (Some(row), uf) = (reader.calib_row(ps.index), reader.poly_flags_for(ps.index)) {
            let (coeff, base) = (row[0], row[1]);
            for &k in &ps.tof_index {
                let rec = ps.grid.mz(k);
                let t = base + (ps.grid.c0 + ps.grid.c1 * k as f64) / coeff;
                let refined = agilent_profile::calibrated_mz(row, uf, t);
                if refined > 0.0 {
                    let ppm = (rec - refined).abs() / refined * 1e6;
                    if ppm > max_ppm {
                        max_ppm = ppm;
                    }
                }
            }
        }
        if max_ppm > global_max_ppm {
            global_max_ppm = max_ppm;
        }
        if matches!(ps.index, 0 | 1 | 2 | 283 | 567) {
            println!(
                "{},{},{:.5},{},{},{},{},{},{},{},{},{},{:.4}",
                ps.index, ps.ms_level, ps.scan_time, ps.tof_index.len(), sum, fk, fv, lk, lv,
                maxv, ps.grid.c0, ps.grid.c1, max_ppm
            );
        }
    }
    eprintln!("run-wide max reconstruction error: {global_max_ppm:.4} ppm");
    Ok(())
}

/// The `--agilent-grid` writer: `spectra_data` on the chunk grid, its schema sampled from one
/// spectrum shaped as `agilent_grid_spectrum` builds them (m/z + intensity; the lane has no mzdata
/// reader to sample from).
fn agilent_grid_writer_builder(
    level: ZstdLevel,
    probe: MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>,
) -> mzpeak_prototyping::writer::MzPeakWriterBuilder {
    MzPeakWriterType::<fs::File>::builder()
        .buffer_size(buffer_spectra())
        .compression(Compression::ZSTD(level))
        .shuffle_mz(true)
        .chunked_encoding(Some(ChunkingStrategy::Grid { chunk_size: GRID_CHUNK_TH, grid: None }))
        .chromatogram_chunked_encoding(None)
        .add_grid_policies(exact_sqrt_grid_policy())
        .sample_array_types_from_spectra(std::iter::once(probe))
}

fn convert_agilent_grid(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    let mut reader = agilent_profile::AgilentProfileReader::open(input)
        .with_context(|| format!("opening Agilent profile .d {}", input.display()))?;

    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let handle = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;

    // The schema probe: the first spectrum, built exactly as the loop below builds them (a second
    // reader, so the stream is not consumed). The vendor's profile vector is PROFILE data and is
    // filed as such (M6).
    let probe = {
        let mut probe = agilent_profile::AgilentProfileReader::open(input)?;
        let ps = probe.next_spectrum()?.with_context(|| format!("no profile spectra in {}", input.display()))?;
        agilent_grid_spectrum(&probe, ps, &mut 0.0, &mut 0)?
    };
    // `--keep-zero-runs` is refused on this lane (`dropped_flags_for`); the environment lever and a
    // config file's `keep_zero_runs` get the same answer in words, since the reader has already
    // left the zero samples out.
    if keep_zero_runs() {
        log::warn!(
            "zero runs are not kept on the --agilent-grid lane (MZPC_KEEP_ZERO_RUNS or a config \
             file's keep_zero_runs): its reader stores a sparse point list (agilent:drop-zero-samples)"
        );
    }
    let mut writer = agilent_grid_writer_builder(level, probe).try_build(handle, true)?;
    add_processing_metadata(&mut writer);

    let mut ms1 = Ms1Chroms::default();
    let cap = max_spectra();
    let mut n = 0usize;
    let mut max_ppm = 0.0f64;
    let mut f32_rounded = 0usize;
    while let Some(ps) = reader.next_spectrum()? {
        if cap.is_some_and(|m| n >= m) {
            break;
        }
        let spec = agilent_grid_spectrum(&reader, ps, &mut max_ppm, &mut f32_rounded)?;
        if synth_chroms {
            ms1.observe(&spec);
        }
        writer.write_spectrum(&spec)?;
        n += 1;
    }
    log::info!(
        "Agilent-grid: wrote {n} profile spectra of {} scan records; the stored quadratic grid is at \
         most {max_ppm:.4} ppm from MassHunter's polynomial-refined m/z (agilent_calibration block){}",
        reader.len(),
        if f32_rounded > 0 { format!(" (WARNING: {f32_rounded} intensities above 2^24 were rounded to Float32)") } else { String::new() }
    );
    // This lane never reaches `assert_source_complete` (a `.d` declares no spectrum count we can
    // read back), so a scan the reader declined to yield would otherwise vanish with exit 0. Name
    // the shortfall — a truncated tail in particular means the archive covers only part of the run.
    if !cap.is_some_and(|m| n >= m) {
        if let Some(what) = reader.skipped().describe() {
            log::warn!("Agilent-grid: {what}");
        }
    }
    let calibrations = reader.calibrations_json();
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, std::iter::empty(), synth_chroms)?;
    let acquisition_block = fixup_run_metadata(&mut writer, input);
    let mut applied = base_transformations(&writer);

    // The reader stores a sparse point list (zero-intensity samples of the dense vendor vector left
    // out, `agilent_profile.rs`) and counts integer intensities into Float32: both declared when they
    // happened.
    for entry in agilent_grid_transformations(reader.zero_samples_dropped(), reader.skipped().all_zero, f32_rounded) {
        declare(&mut applied, entry);
    }
    applied.extend(chromatogram_transforms);
    // The grid rows carry the bare quadratic — the vendor's OWN bin ordinal `k` under each scan's
    // `MS:1003825 [c0, c1, 1]` — which is what every reader decodes. MassHunter's m/z subtracts a
    // per-CalibrationID polynomial from it (`ValueUseFlags`, up to ~7.5 ppm on MTBLS1334); that is
    // not a sqrt grid, so the vendor's calibration rows ride verbatim here for a reader that wants
    // it: `t = base + (c0 + c1·k)/coeff; mz = (coeff·(t−base))² − poly(clip(t, left, right))`, the
    // row selected by the spectrum's `agilent_calibration_id` parameter. `max_bare_grid_ppm` is how
    // far the stored grid values sit from that, at worst, over this run.
    let cal = serde_json::json!({
        "vendor": "agilent",
        "declared_grid": "MS:1003825 [c0, c1, 1] per spectrum: the bare quadratic, mz = (c0 + c1*k)^2",
        "refined_mz": "t = base + (c0 + c1*k)/coeff ; mz = (coeff*(t-base))^2 - poly(clip(t,left,right))",
        "per_spectrum": "agilent_calibration_id",
        "calibrations": calibrations,
        "max_bare_grid_ppm": max_ppm,
    });
    // A capped run stops early on request. An uncapped one whose MSProfile.bin ended before its scan
    // records is partial too, and says so offline instead of only in the log.
    let index_blocks: Vec<(String, serde_json::Value)> = acquisition_block
        .into_iter()
        .chain(std::iter::once(("agilent_calibration".to_string(), cal)))
        .chain(partial_marker(input, cap, n).or_else(|| agilent_truncation_marker(cap, reader.skipped(), reader.len(), n)))
        .chain(std::iter::once(transformations_block(&applied)))
        .collect();
    // No aux: this lane has no `--image`/`--sdrf` parameters (`run` refuses both here).
    finish_archive(writer, tmp_guard, output, input, vendor, None, &index_blocks)
}

/// Integer counts as the Float32 intensity column stores them, counting the values it cannot hold
/// exactly (above 2^24 an f32 rounds): the `agilent:intensity-f32-rounding` transformation.
fn intensities_as_f32(values: &[u32], rounded: &mut usize) -> Vec<f32> {
    values
        .iter()
        .map(|&v| {
            let f = v as f32;
            if f as f64 != v as f64 {
                *rounded += 1;
            }
            f
        })
        .collect()
}

/// The `--agilent-grid` lane's own `transformations` entries, each only when it happened:
/// `agilent:drop-zero-samples` when the reader left zero-intensity samples (or a whole all-zero
/// scan) out of its sparse point lists, `agilent:intensity-f32-rounding` when a count above 2^24
/// was rounded into the Float32 intensity column.
fn agilent_grid_transformations(zero_samples: usize, all_zero_scans: usize, f32_rounded: usize) -> Vec<String> {
    let mut out = Vec::new();
    if zero_samples > 0 || all_zero_scans > 0 {
        out.push("agilent:drop-zero-samples".to_string());
    }
    if f32_rounded > 0 {
        out.push("agilent:intensity-f32-rounding".to_string());
    }
    out
}

/// The `partial` block for an `--agilent-grid` run whose `MSProfile.bin` ends before its scan
/// records do (an interrupted acquisition: the reader stops at the first segment past the end of
/// the file). A run the cap (`MZPC_MAX_SPECTRA`) stopped carries the cap's own marker instead; a
/// cap above the number of readable records stops nothing, and the tail is marked here all the same.
fn agilent_truncation_marker(
    cap: Option<usize>,
    skipped: agilent_profile::SkipTally,
    scan_records: usize,
    written: usize,
) -> Option<(String, serde_json::Value)> {
    if cap.is_some_and(|m| written >= m) || skipped.truncated_tail == 0 {
        return None;
    }
    Some((
        "partial".to_string(),
        serde_json::json!({
            "partial": true,
            "cause": "MSProfile.bin ends before its scan records (interrupted acquisition)",
            "source_declared": scan_records,
            "spectra_written": written,
            "scan_records_not_read": skipped.truncated_tail,
        }),
    ))
}

/// Build one mzPeak spectrum from an Agilent profile spectrum: the integer `tof_index` (Int32) +
/// integer intensity (as Float32, exact for counts < 2^24), the per-spectrum grid as the
/// `MS:1003825` model on the m/z array, and the distance to the polynomial-refined MassHunter m/z.
fn agilent_grid_spectrum(
    reader: &agilent_profile::AgilentProfileReader,
    ps: agilent_profile::ProfileSpectrum,
    max_ppm: &mut f64,
    f32_rounded: &mut usize,
) -> Result<MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>> {
    let grid = ps.grid;
    // How far the stored representation — the bare quadratic `(c0 + c1·k)²` every reader decodes —
    // sits from MassHunter's polynomial-refined m/z, at worst. The refinement itself is in the
    // `agilent_calibration` index block.
    if let (Some(row), uf) = (reader.calib_row(ps.index), reader.poly_flags_for(ps.index)) {
        let (coeff, base) = (row[0], row[1]);
        for &k in &ps.tof_index {
            let t = base + (grid.c0 + grid.c1 * k as f64) / coeff;
            let target = agilent_profile::calibrated_mz(row, uf, t);
            if !(target > 0.0) {
                continue;
            }
            let ppm = (grid.mz(k) - target).abs() / target * 1e6;
            if ppm > *max_ppm {
                *max_ppm = ppm;
            }
        }
    }

    let intensity = intensities_as_f32(&ps.intensity, f32_rounded);

    let (out, recon) = sqrt_grid_arrays(grid.c0, grid.c1, &ps.tof_index, &intensity)?;

    let mut descr = mzdata::spectrum::SpectrumDescription::default();
    descr.index = ps.index;
    descr.id = format!("scan={}", ps.index + 1);
    descr.ms_level = ps.ms_level;
    // `MSProfile.bin` IS the profile vector: say so. (Until 0.10.1 this lane declared Centroid to
    // reach the peaks facet — the only facet that then declared `tof_index` — so every spectrum of
    // an Agilent-grid archive was labelled a centroid spectrum; M6.)
    descr.signal_continuity = mzdata::spectrum::SignalContinuity::Profile;
    // Polarity comes from the scan record's own `IonPolarity` field (MSScan.bin), NOT from a
    // default: this lane used to hardcode Negative because the dataset it was written against
    // (MTBLS1334) happened to be negative-mode, which mislabelled every positive-mode `.d` — both
    // profile-bearing corpus files (MSV000090203 FM_01_Pos, agilent-qtof …-pos-S25) are positive.
    // `IonPolarity` is `minOccurs="0"`, so a schema without it — and the vendor's own
    // `Unassigned`/`Mixed` codes — leave the column NULL ("not stated") rather than inventing one.
    descr.polarity = match ps.polarity {
        agilent_profile::Polarity::Positive => mzdata::spectrum::ScanPolarity::Positive,
        agilent_profile::Polarity::Negative => mzdata::spectrum::ScanPolarity::Negative,
        agilent_profile::Polarity::Unknown => mzdata::spectrum::ScanPolarity::Unknown,
    };
    // Which `calibrations` row refines this scan (per-run-constant in practice): a plain user
    // param, kept in the spectrum's parameter list.
    descr.add_param(Param::new_key_value("agilent_calibration_id", ps.calibration_id as i64));
    // Summary terms from the STORED points — the bare grid values, not the refined m/z.
    set_gridded_spectrum_summary(&mut descr, &recon, &intensity);
    // Set retention time on the scan event.
    let mut acq = mzdata::spectrum::Acquisition::default();
    if let Some(ev) = acq.first_scan_mut() {
        ev.start_time = ps.scan_time;
    } else {
        let mut ev = mzdata::spectrum::ScanEvent::default();
        ev.start_time = ps.scan_time;
        acq.scans.push(ev);
    }
    descr.acquisition = acq;

    Ok(MultiLayerSpectrum::new(descr, Some(out), None, None))
}

#[allow(clippy::too_many_arguments)]
fn convert_file(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    // `None` = not given. The mzML path below treats that as `Off`; the native SCIEX lane (which
    // also only ever sees decoded f64) treats it as `Auto` — see `Cli::tof_grid`.
    tof_grid: Option<TofGridMode>,
    images: &[PathBuf],
    sdrf: Option<&Path>,
    tims_recalibration: bool,
    // The `conversion_route` block when another lane handed the input over (the timsTOF fallback).
    route: Option<(String, serde_json::Value)>,
) -> Result<()> {
    // --image / --sdrf are only honored on the mzML/imzML reader path below. A vendor-format input
    // (TSF/BAF/Agilent/SciEX/Waters) routes to a dedicated converter that does not embed them — warn
    // rather than silently dropping a user-supplied path. (`run` now refuses the combination before
    // getting here — `Lane::VendorReader` — so this fires only for callers that bypass `run`.)
    #[allow(unused_mut)]
    let mut routes_to_vendor = is_tsf_dir(input);
    #[cfg(any(windows, target_os = "linux"))]
    {
        routes_to_vendor = routes_to_vendor || is_baf_dir(input);
    }
    #[cfg(windows)]
    {
        routes_to_vendor =
            routes_to_vendor || is_agilent_d(input) || is_wiff(input) || is_waters_raw(input);
    }
    if routes_to_vendor && (!images.is_empty() || sdrf.is_some()) {
        log::warn!(
            "--image/--sdrf are only supported for mzML/imzML inputs; ignoring them for vendor input {}",
            input.display()
        );
    }

    if is_tsf_dir(input) {
        return convert_tsf(input, output, chunk, zstd_level, vendor, synth_chroms);
    }
    #[cfg(any(windows, target_os = "linux"))]
    if is_baf_dir(input) {
        return convert_baf(input, output, chunk, zstd_level, vendor, synth_chroms);
    }
    #[cfg(windows)]
    if is_agilent_d(input) {
        // Agilent ion-mobility (6560 IM-QTOF) needs the MIDAC SDK to read the drift dimension, and
        // this converter has no MIDAC reader; non-IM Agilent uses MHDAC. The file says which it is
        // (`AcqData/IMSFrame.bin`), so an IM-QTOF `.d` is refused here rather than flattened through
        // MHDAC without its drift dimension. The box harness routes the refusal to msconvert by
        // matching "is an Agilent IM-QTOF run".
        if is_agilent_ims_d(input) {
            bail!(
                "{} is an Agilent IM-QTOF run (AcqData/IMSFrame.bin present): the native lane cannot \
                 carry its drift dimension; convert this run with --via-msconvert",
                input.display()
            );
        }
        if tof_grid.is_some() {
            log::warn!(
                "--tof-grid is not applied on the native Agilent (MHDAC) lane: m/z is the f64 the \
                 vendor library returns; use --via-msconvert --tof-grid for the statistical grid or \
                 --agilent-grid for the flight-time grid of a profile .d"
            );
        }
        return convert_agilent(input, output, chunk, zstd_level, vendor, synth_chroms);
    }
    #[cfg(windows)]
    if is_wiff(input) {
        return convert_sciex(input, output, chunk, zstd_level, vendor, synth_chroms, tof_grid);
    }
    #[cfg(windows)]
    if is_waters_raw(input) {
        return convert_waters(input, output, chunk, zstd_level, vendor, synth_chroms);
    }
    #[cfg(windows)]
    if is_lcd(input) {
        return convert_shimadzu(input, output, chunk, zstd_level, vendor, synth_chroms, representation());
    }
    // mzdata's quick-xml reader assumes UTF-8 and panics on Latin-1/windows-1252 high bytes
    // (e.g. zenodo DESI imzML declare ISO-8859-1). If the input declares a non-UTF-8 encoding,
    // transcode it to a throwaway UTF-8 temp first and read from there. `_utf8` is an RAII guard:
    // it deletes the temp dir (transcoded file + hardlinked .ibd sidecar) on every exit path.
    // Both workarounds are XML-FILE-only. A directory vendor unit still reaching here — a TDF `.d`
    // under `--no-ims-compact`, or the ims-compact decompress fallback — would have its directory fd
    // `read()` and fail EISDIR ("Is a directory") before the reader ever opened it. `convert_to_mzml`
    // has always gated these on `is_file()`; this lane did not.
    let (_gz, _utf8, _sanitized, typed, read_path): (
        Option<GunzipGuard>,
        Option<TranscodeGuard>,
        Option<SanitizedTemp>,
        Option<TranscodeGuard>,
        PathBuf,
    ) = if input.is_file() {
            // Gunzip first: the transcode and sanitize stages sniff XML bytes, which do not exist
            // until the stream is decompressed. `input` itself stays the provenance path.
            let gz = gunzip_to_temp(input)?;
            let plain: &Path = gz.as_ref().map(|g| g.file.as_path()).unwrap_or(input);
            let utf8 = transcode_to_utf8(plain)?;
            let utf8_path: PathBuf = utf8
                .as_ref()
                .map(|g| g.file.clone())
                .unwrap_or_else(|| plain.to_path_buf());
            // mzdata panics on an empty self-closing <referenceableParamGroup/> that is later
            // referenced (ProteomeDiscoverer emits these). If present, convert from a sanitized copy
            // instead. Sanitize the already-UTF-8 file so both workarounds compose. The copy is an
            // RAII guard like `_utf8`: removed on every exit path, not only after a successful run.
            let sanitized = sanitize_param_groups(&utf8_path)?.map(SanitizedTemp);
            let read = sanitized.as_ref().map(|s| s.0.clone()).unwrap_or(utf8_path);
            // An imzML typing an array with the imaging vocabulary's obsolete integer terms: read
            // from a copy naming the PSI-MS terms, declared below (`imaging_applied`).
            let typed = replace_obsolete_integer_terms(&read, &format!("; declared as {}", imaging::INTEGER_TYPE_AS_PSI_MS))?;
            let read = typed.as_ref().map(|g| g.file.clone()).unwrap_or(read);
            (gz, utf8, sanitized, typed, read)
        } else {
            (None, None, None, None, input.to_path_buf())
        };
    let literal_cv = preserve_literal_mzml_cv(&read_path)?;
    let read_path = literal_cv.as_ref().map(|copy| copy.file.clone()).unwrap_or(read_path);
    let read_path: &Path = read_path.as_path();
    if is_tdf_dir(input) {
        bruker_native::refuse_timsrust_lookalikes(input)?; // mzdata opens a TDF .d through timsrust
    }
    let mut reader = MZReaderType::<_, CentroidPeak, DeconvolutedPeak>::open_path(read_path)
        .with_context(|| format!("opening {}", input.display()))
        .map_err(|e| tdf_open_error(input, e))?;
    // Before the TOF-grid branch below, which is handed this reader.
    recover_chromatogram_index(&mut reader, input, read_path);
    // mzdata applies a TDF's MzCalibration rows by default and reads every row as ModelType 1; a
    // ModelType-2 row's C3/C4 then become a cubic term and an m/z shift (m/z 270 → 21 on the SBA415
    // run). Until mzdata handles the model type, such a file is read on timsrust's two-point chord —
    // an approximation, declared below — rather than on a model that is wrong.
    let tdf_chord = mzdata_tdf_needs_chord(&mut reader, input, &format!("declared as {TDF_CHORD_TRANSFORMATION}"));
    // `--lossless` compares what is stored with what the FILE declares, which only an mzML or
    // imzML states (binary types, array lengths). A Thermo `.raw` or a TDF arrives through a
    // library that has already computed its m/z; `run` cannot tell those from an mzML by lane.
    if lossless() && !matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_)) {
        bail!(
            "--lossless is checked for mzML and imzML inputs only, and {} is read as {}: the \
             converter could not show that the stored signal equals the source bit for bit. \
             Convert without it (`transformations` and `fidelity` in the archive index state what \
             was changed and by how much).",
            input.display(),
            reader_format(&reader)
        );
    }

    let is_imzml = matches!(reader, MZReaderType::IMzML(_));

    // Sample real m/z before choosing an encoding: numpress-linear and delta win on opposite kinds
    // of data, and which one this file holds cannot be told from its name. Spread the probes across
    // the run rather than taking the first few, which on a DIA file would be all one window.
    let probes: Vec<mzdata::spectrum::MultiLayerSpectrum> = {
        let n = reader.len();
        let step = (n / 6).max(1);
        let v: Vec<_> = (0..n)
            .step_by(step)
            .take(6)
            .filter_map(|i| reader.get_spectrum_by_index(i))
            .collect();
        reader.reset();
        v
    };

    // An m/z or intensity array the source types with no term the reader knows cannot be written:
    // refused here for the sampled spectra, before the output exists, and per spectrum below.
    let scan_lane = matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_));
    if scan_lane {
        probes.iter().try_for_each(require_typed_arrays)?;
    }

    // Imaging (`imaging::detect`): imzML always, a Bruker MALDI `.d` (mzdata's TDF lane,
    // `--no-ims-compact`), or any input whose spectra state positions. The probes see six spectra,
    // so an mzML whose probes state none is searched in full for the position accessions — bytes,
    // not a second decode (review 2026-09-30 B11). Decided before the TOF-grid lane, which has no
    // imaging handling.
    let mut stated_z = probes.iter().any(|s| s.acquisition().scans.iter().any(|sc| sc.get_param_by_curie(&curie!(IMS:1000052)).is_some()));
    let mut searched = false;
    let detected = imaging::detect(input, is_imzml, &probes).or_else(|| {
        if !matches!(reader, MZReaderType::MzML(_)) {
            return None;
        }
        searched = true;
        let [x, y, z] = imaging::file_mentions(read_path, ["IMS:1000050", "IMS:1000051", "IMS:1000052"]).unwrap_or_else(|e| {
            log::warn!("imaging positions not searched for in {}: {e}", input.display());
            [false; 3]
        });
        stated_z |= z;
        (x && y).then(|| {
            log::info!("positions stated beyond the sampled spectra: imaging input");
            imaging::Detected::ScanPositions
        })
    });
    // `--pixel-size` sizes a pixel grid: a run that has none is refused before anything is written.
    let user_pixel_size = imaging::user_pixel_size();
    if let (Some(u), None) = (&user_pixel_size, &detected) {
        bail!("--pixel-size {}: {} is not an imaging run (no pixel positions were found): there is no grid to size", u.text(), input.display());
    }
    // A z the probes miss is searched for the same way (an imzML's text is its header and scans, the
    // arrays live in the `.ibd`); it used to stay a generic scan param with no `position_z` column.
    if scan_lane && detected.is_some() && !searched && !stated_z {
        stated_z = imaging::file_mentions(read_path, ["IMS:1000052"]).map_or_else(
            |e| {
                log::warn!("position z not searched for in {}: {e}", input.display());
                false
            },
            |[z]| z,
        );
    }

    // TOF-grid m/z encoding (SCIEX / exact-lattice TOF): if requested, sample spectra and try to fit
    // a per-run integer flight-time grid `sqrt(m/z)=c0+c1·k`. When every sampled point reconstructs
    // within `tof_grid::ppm_tol()` we store `tof_index` (Int32) instead of f64 m/z. `auto` falls
    // back to the standard f64 path when the fit fails; `on` errors. Scoped to the mzML path (this
    // `open_path` branch only). Not given = `off`: exact f64 is the safe default here.
    let tof_grid = tof_grid.unwrap_or_default();
    if tof_grid != TofGridMode::Off && detected.is_some() {
        // `convert_file_tof_grid` writes no position columns, no IMS entry and no marker: the run's
        // positions would become ordinary params (review 2026-09-30 B9). Skipped, `on` included.
        log::warn!(
            "--tof-grid not applied: {} is an imaging run and the TOF-grid lane has no imaging \
             handling; converting it on the standard lane with f64 m/z",
            input.display()
        );
    } else if tof_grid != TofGridMode::Off {
        match try_fit_tof_grid(&mut reader) {
            Some(fit) => {
                log::info!(
                    // Do not call this "lossless": the gate is a ppm BOUND, so a passing fit
                    // still quantizes m/z and the archive says so (`mz_reconstruction:
                    // bounded-lossy`). Claiming exactness in the log while writing a bound into
                    // the file is how a user ends up trusting fidelity the archive never asserted.
                    "TOF-grid: fit accepted within tolerance (c0={:.6} c1={:.6e}, max {:.4} ppm of {:.4} ppm allowed, median {:.4} ppm, k≤{}, median dk={}); storing tof_index instead of f64 m/z",
                    fit.grid.c0, fit.grid.c1, fit.max_ppm, tof_grid::ppm_tol(), fit.median_ppm, fit.max_k, fit.median_dk
                );
                // PER-SPECTRUM routing: off-grid spectra (MS2 / sparse / off-lattice) are stored as
                // exact f64 m/z in the `spectra_data` facet, while griddable spectra use `tof_index`.
                // There is no longer a whole-run fallback — a single archive holds both facets.
                return convert_file_tof_grid(input, read_path, output, zstd_level, vendor, synth_chroms, reader, fit.grid, images, sdrf, tdf_chord);
            }
            None => {
                if tof_grid == TofGridMode::On {
                    bail!(
                        "--tof-grid on: input {} is not griddable (no per-run integer TOF lattice \
                         reconstructing within {:.2} ppm); use --tof-grid auto to fall back to \
                         f64 m/z",
                        input.display(), tof_grid::ppm_tol()
                    );
                }
                log::info!(
                    "TOF-grid auto: no grid fit within {:.2} ppm — keeping standard f64 m/z",
                    tof_grid::ppm_tol()
                );
            }
        }
    }

    // imzML: the header's file content (storage mode `IMS:1000030/31`, UUID `IMS:1000080`, the
    // `.ibd` checksum), read once here for two decisions taken before the output exists and reused
    // below for the provenance. The `.ibd` is where mzdata looks for it.
    let imzml_content: Option<Vec<imaging::RawParam>> = is_imzml.then(|| {
        imaging::read_file_content(read_path).unwrap_or_else(|e| {
            log::warn!("imzML file provenance not read: {e:#}");
            Vec::new()
        })
    });
    let ibd_path = is_imzml.then(|| imaging::ibd_beside(input).or_else(|| imaging::ibd_beside(read_path))).flatten();
    // An `.ibd` that begins with another UUID than the header states is not this imzML's, and its
    // signal could be another run's: refused, before anything is written, unless `--force` (owner
    // decision D7; the full hash check below then warns and declares it). The one imaging check
    // that refuses: a wrong checksum means a damaged copy of the right data, a wrong UUID may mean
    // the wrong data.
    if let (Some(content), Some(ibd), false) = (&imzml_content, &ibd_path, force()) {
        match imaging::ibd_uuid(ibd) {
            Ok(found) => {
                if let Some((stated, found)) = imaging::uuid_mismatch(content, &found) {
                    return Err(ibd_uuid_mismatch_error(ibd, stated, found));
                }
            }
            Err(e) => log::warn!("the .ibd UUID was not checked before writing: {e:#}"),
        }
    }
    // A continuous-mode imzML stores one m/z array for every pixel. Masked, each pixel kept a
    // different subset of it, under its own numpress fixed points, and one source m/z decoded to
    // several values across pixels (171.33333 → 8 values in the 9 pixels of `Example_Continuous`,
    // HUPO-PSI/mzPeak-specification#23); the zero runs are kept on such a file without being asked
    // (owner decision D2), and whether every spectrum did hold the same array is checked in the
    // write loop (`metadata.imaging.shared_mz_axis`). `--keep-zero-runs` stays the override for
    // processed-mode input.
    let storage_mode = imzml_content.as_deref().and_then(imaging::storage_mode);
    let continuous = storage_mode == Some("continuous");
    let mask_off = keep_zero_runs() || continuous;
    if continuous && !keep_zero_runs() {
        log::info!(
            "continuous-mode imzML (IMS:1000030): zero runs kept, so every pixel decodes to the one m/z axis the file \
             stores; no zero-run-mask (as under --keep-zero-runs)"
        );
    }

    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let handle = fs::File::create(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;

    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;

    let chunk = refine_chunking(&sample_mz_from(&probes), chunk);
    // The default m/z encoding, from a sample of the run: delta where every sampled m/z is a 32-bit
    // value, else the smaller of delta and numpress-linear (`choose_mz_encoding`; the block states
    // the choice). An explicit `--no-numpress` or `--layout point` is left alone. The trial writes
    // its sample with the mask this run writes with (`mask_off`: `--keep-zero-runs`, or a
    // continuous-mode imzML), so the bytes it weighs are the bytes the archive gets.
    let (chunk, mz_block) = {
        let n = reader.len();
        let sample_len = max_spectra().map_or(n, |m| m.min(n));
        let mut by_index = |i: usize| reader.get_spectrum_by_index(i).ok_or_else(|| anyhow!("spectrum {i} could not be read"));
        let decided = choose_mz_encoding(chunk, &probes, sample_len, &mut by_index, level, mask_off, output, false)?;
        reader.reset();
        decided
    };

    // FIXED-POINT m/z LATTICE (see `mz_lattice`). The same probes decide, from the CENTROID values
    // only, whether this run's peaks are vendor integers over a power of ten (Shimadzu `MassHigh`
    // at 1e-9 Da, the LabSolutions mzML export of it). When they are, the peaks facet takes the
    // reference implementation's FITTED linear grid (`lattice_fit_grid_policy`, chunk-grid layout,
    // within `GRID_FIT_TOL_DA`): −10.6 % against the 0.13 Int64 lattice on DIA_Hela_20ng, and
    // upstream's own encoding. It supersedes NOTHING on the data facet: profile arrays keep `chunk`
    // exactly as refined above, including the `--no-numpress` / `--layout point` / explicit-strategy
    // choices, so a profile-only lattice input is byte-identical to before (the route needs
    // centroids to fire). `--no-mz-lattice` (or $MZPC_NO_MZ_LATTICE) opts out, and so does
    // `--layout point` (`chunk` is `None`): the grid is a chunk layout, and a chunked peaks facet
    // beside the point data facet mixed two layout families in one entity (review 2026-09-30 §E).
    let lattice = chunk.is_some() && mz_lattice_enabled() && probe_lattice_scale(&probes).is_some();
    if lattice {
        log::info!(
            "centroid m/z is on a fixed-point lattice; storing the peaks facet on the fitted linear \
             grid (chunk grid, every value within {GRID_FIT_TOL_DA:e} Da; --no-mz-lattice keeps f64 m/z)"
        );
    }

    // The PEAK facet takes the DATA facet's chunking strategy. That is conformance before it is tuning:
    // `docs/conformance.md` item 4 lets no entity mix layout families, and `spectra_data` and
    // `spectra_peaks` are both `spectrum`. Choosing per facet, by whichever held more points, once wrote
    // exactly that mix on every dual-representation archive (a Shimadzu `.lcd` whose centroid facet
    // mzPeakViewer then could not read at all). Matching was also the smaller choice on the file that
    // motivated the heuristic (HEK_PosOAD1: 33,392,175 B against 35,018,328 B mixed); a centroid-only
    // run keeps the whole chunked-peaks win (-46% on Shimadzu `.lcd`), and a profile run with a small
    // centroid sidecar pays for it (+34% on that facet, ~3% of the archive; a Thermo LTQ Velos file).
    // The exceptions are deliberate: the lattice grid on the peaks facet, and the timsTOF ims-compact
    // archive's chunked peaks beside point data (2026-09-02; the writer logs the deviation).
    let mut builder = MzPeakWriterType::<fs::File>::builder()
        .chunked_encoding(chunk.clone())
        .peaks_chunked_encoding(if lattice {
            Some(ChunkingStrategy::Grid { chunk_size: GRID_PEAK_CHUNK_TH, grid: None })
        } else {
            chunk
        })
        // ponytail: chromatograms are POINT layout, never chunked. Passing the spectrum strategy
        // here produced a `chunk` struct with no chunk_start/chunk_end columns, so the chunk builder
        // saw an empty main axis, wrote 0 time and 0 intensity points, and spilled the whole
        // intensity array into an uncompressed `auxiliary_arrays` blob in chromatograms_metadata —
        // losing the time axis outright. 99 of 330 reference archives are affected. A chromatogram
        // is a few thousand points; chunking bought nothing.
        .chromatogram_chunked_encoding(None)
        .buffer_size(buffer_spectra())
        .compression(Compression::ZSTD(level))
        // Float m/z of a point facet (`--layout point`, the lattice's f64 fallback):
        // BYTE_STREAM_SPLIT, no dictionary. Chunk facets are unaffected.
        .shuffle_mz(true);

    // Derive the data schema from the data actually present (one m/z + one intensity column at
    // their source dtype) so points land in point.mz/point.intensity, not auxiliary_arrays.
    if lattice {
        builder = builder.add_peak_grid_policies(lattice_fit_grid_policy());
    }
    builder = builder.sample_array_types_from_spectrum_source(&mut reader);
    builder = if lossless() {
        // `--lossless` writes a centroid spectrum's own arrays (see the write loop), so the peak
        // facet's columns take the binary types the file declares, from the same arrays.
        builder.sample_array_types_for_peaks_from_spectra(probes.iter().cloned().map(without_peak_sets))
    } else {
        builder.sample_array_types_for_peaks_from_spectrum_source(&mut reader)
    };
    builder = builder.sample_array_types_from_chromatograms(chromatogram_schema_samples(&mut reader, read_path));

    // The zero-run mask, unless `--keep-zero-runs` / `--lossless` keeps every profile point, or
    // the input is a continuous-mode imzML (`mask_off`, above).
    let mut writer = builder.try_build(handle, !mask_off)?;

    // Positions stated as scan cvParams (imzML, an mzML with positions) are promoted to the
    // `position_*` columns. Their column mappings name IMS terms, so the IMS vocabulary is declared
    // with them (conformance rule 3), whether or not a position survives; the marker waits for one.
    // A MALDI `.d` goes through `enable_bruker_imaging` below.
    let (maldi, scan_positions) = match detected {
        Some(imaging::Detected::BrukerMaldi(m)) => (Some(m), None),
        Some(d) => (None, Some(d)),
        None => (None, None),
    };
    if scan_positions.is_some() {
        log::info!("imaging input: adding position columns + IMS cv");
        writer.spectrum_entry_buffer_mut().add_imaging_position_visitors();
        // Position z only when the file states one: a column of nulls on every other archive.
        if stated_z {
            writer.spectrum_entry_buffer_mut().add_imaging_position_z_visitor();
        }
        writer.controlled_vocabularies_mut().push(ControlledVocabulary::IMS.into());
    }

    writer.copy_metadata_from(&reader);
    // imzML: put back the file provenance mzdata consumes, check the pixel size, and write the
    // obsolete scan term "one way" as flyback — each change declared (`imaging`).
    let mut imaging_applied: Vec<&'static str> = Vec::new();
    let mut imaging_block: Option<serde_json::Value> = None;
    // The imzML rule's word on each `<scanSettings>`: how the size it kept was settled, by id.
    let mut fix_sources: std::collections::HashMap<String, &'static str> = std::collections::HashMap::new();
    // Whether the pixel-size rule read this input's scan settings (imzML only): a lone `IMS:1000046`
    // still there afterwards is one the rule kept. On any other lane nothing tested it.
    let mut pixel_size_checked = false;
    // The imzML's `.ibd`, hashed: `(file name, what the hashes say)`.
    let mut ibd: Option<(String, imaging::IbdCheck)> = None;
    if let MZReaderType::IMzML(_) = &reader {
        if typed.is_some() {
            imaging_applied.push(imaging::INTEGER_TYPE_AS_PSI_MS);
        }
        let content: &[imaging::RawParam] = imzml_content.as_deref().unwrap_or(&[]);
        writer.file_description_mut().contents.extend(imaging::provenance_params(content));
        // The `.ibd` against the checksum the header states. The stated value stays as written
        // (fidelity L0, above); a mismatch is declared, with the hash found in the marker — the
        // conversion goes on (owner decision D7: a wrong checksum is a damaged copy of the right
        // data). A UUID mismatch got here only under `--force` (refused above without it).
        if let Some(path) = ibd_path.clone() {
            match imaging::check_ibd(&path, content) {
                Ok(check) => {
                    let mismatches: Vec<String> = check
                        .mismatches()
                        .map(|(acc, stated, found)| format!("{acc} states {stated}, the file hashes to {found}"))
                        .collect();
                    if !mismatches.is_empty() {
                        log::warn!(
                            "{}: the .ibd does not match the checksum the imzML states ({}); the stated value is kept, declared as {}",
                            path.display(),
                            mismatches.join("; "),
                            imaging::IBD_CHECKSUM_MISMATCH
                        );
                        imaging_applied.push(imaging::IBD_CHECKSUM_MISMATCH);
                    }
                    // The UUID pairs the two files: a mismatch was refused above unless `--force`,
                    // and forced it is warned about, declared and recorded (owner decision D7).
                    if let Some((stated, found)) = check.uuid_mismatch() {
                        log::warn!(
                            "{}: the .ibd begins with {}, the imzML states {stated}: they are not the pair the \
                             imzML describes; converted under --force, the stated value kept, declared as {} (the UUID found \
                             is in metadata.imaging.provenance.ibd_uuid_found)",
                            path.display(),
                            imaging::found_uuid_text(found),
                            imaging::IBD_UUID_MISMATCH
                        );
                        imaging_applied.push(imaging::IBD_UUID_MISMATCH);
                    }
                    ibd = Some((path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), check));
                }
                Err(e) => log::warn!("the .ibd checksum was not checked: {e:#}"),
            }
        }
        let mut fixes = match imaging::read_scan_settings(read_path) {
            Ok(s) => {
                pixel_size_checked = true;
                imaging::pixel_size_fixes(&s)
            }
            Err(e) => {
                log::warn!("imzML pixel-size check skipped: {e:#}");
                Vec::new()
            }
        };
        if let Some(list) = writer.scan_settings_mut() {
            for settings in list.iter_mut() {
                if let Some(f) = fixes.iter_mut().find(|f| f.settings_id == settings.id) {
                    imaging::apply(f, settings);
                    if imaging::check_written_units(f, settings) {
                        imaging_applied.push(imaging::UNIT_FROM_NAME);
                    }
                }
                if imaging::one_way_to_flyback(settings) {
                    imaging_applied.push(imaging::ONE_WAY_AS_FLYBACK);
                }
            }
        }
        for f in &fixes {
            for m in f.unit_mismatches.iter().chain(&f.written_units) {
                log::warn!("imzML scan settings {}: {m}", f.settings_id);
            }
            for m in &f.extent_mismatches {
                log::warn!("imzML scan settings {}: pixel size written as stated, but {m} (listed in imaging_pixel_size)", f.settings_id);
            }
            if !f.transformations.is_empty() {
                log::warn!("imzML scan settings {}: pixel size — {} ({})", f.settings_id, f.case, f.detail);
                imaging_applied.extend(f.transformations.iter().copied());
            }
        }
        if !fixes.is_empty() {
            imaging_block = Some(fixes.iter().map(imaging::fix_json).collect());
        }
        fix_sources = fixes.iter().map(|f| (f.settings_id.clone(), f.source())).collect();
    }
    // `--pixel-size` against what the source states (after the imzML rule): a contradiction is
    // refused here, before any spectrum is written; the size itself is written once the pixel
    // counts are known, below.
    if let Some(u) = &user_pixel_size {
        imaging::check_user_pixel_size(writer.scan_settings().and_then(|l| imaging::grid(l)), u, "the source's scan settings")?;
    }
    let mut source_refs = None;
    if matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_)) {
        decode_pwiz_ids(&mut writer);
        let refs = mzml_refs::DanglingRefs::check(read_path, &mut writer);
        refs.preserve_vocabularies(writer.controlled_vocabularies_mut());
        source_refs = Some(refs);
    }
    // The header's `<contact>`, which mzdata's model drops: carried into `file_description.contacts`
    // under `--keep-contact` ([`finish_archive`] merges the block), else noted and left out.
    let contacts = header_contacts(input, read_path, scan_lane);
    add_processing_metadata(&mut writer);

    // Keep the ion-mobility dimension for TDF (do not flatten 3D frames).
    if let MZReaderType::BrukerTDF(tdf) = &mut reader {
        tdf.set_consolidate_peaks(false);
    }
    // TDF through mzdata (`--no-ims-compact`): mzdata's precursor / scan / window-limit 1/K0 params
    // are timsrust-linear while its arrays are ModelType-2 — remap them onto the same vendor model
    // the ims-compact lane writes (or, under `--no-tims-recalibration`, leave them linear as that
    // lane does), order the window-limit pair, and attach the MZP:1000006/7 window band (see the
    // type docs).
    let tdf_remap = if matches!(reader, MZReaderType::BrukerTDF(_)) {
        match bruker_native::TdfMobilityRemap::open_with(input, tims_recalibration) {
            Ok(r) => {
                ensure_mzp_cv(&mut writer);
                Some(r)
            }
            Err(e) => {
                log::warn!(
                    "TDF mobility remap unavailable ({e:#}); precursor 1/K0 stays on timsrust's \
                     linear approximation and the isolation-window band is not written"
                );
                None
            }
        }
    } else {
        None
    };
    // A MALDI timsTOF run through mzdata (`--no-ims-compact`): each frame's raster position.
    if let Some(m) = &maldi {
        enable_bruker_imaging(&mut writer, m)?;
    }
    // Thermo precursor windows the reader library computed without a stated width are written
    // target-only (`thermo_isolation`); the count is declared in `transformations` below.
    let mut thermo_windows = matches!(reader, MZReaderType::ThermoRaw(_))
        .then(|| thermo_isolation::UnstatedWidthGuard::open(read_path));
    // The vendor's centroid lists beside (or instead of) Thermo profile spectra (`--representation`).
    let mut thermo_centroids = matches!(reader, MZReaderType::ThermoRaw(_))
        .then(|| thermo_centroids::VendorCentroids::open(read_path))
        .flatten();

    let mut n = 0usize;
    let cap = max_spectra();
    let mut ms1 = Ms1Chroms::default();
    // The fidelity block's source side: points and, for mzML and imzML (whose arrays arrive at
    // their declared binary types), the numeric types.
    let mut source_tally = fidelity::SourceTally::new(matches!(reader, MZReaderType::MzML(_) | MZReaderType::IMzML(_)));
    // A TDF through mzdata's reader (`--no-ims-compact`): the points handed over per frame against
    // `Frames.NumPeaks`. The reader yields one spectrum per isolation window of a PASEF frame and
    // nothing for the scans outside them, so its own count cannot show what it left out.
    let mut tdf_points = tdf_frame_points(&reader, input);
    // Whether any spectrum was actually re-ordered below — declared in `transformations` so a
    // reader knows the stored point order is not the source's.
    let mut resorted = false;
    let mut extent = imaging::Extent::default();
    // Scans written with a position, scans whose position was removed, and scans whose z alone was
    // (`drop_invalid_positions`).
    let (mut positioned, mut unpositioned, mut z_removed) = (0usize, 0usize, 0usize);
    // How many spectra carry a scan start time other than 0, which mzdata also gives a scan that
    // states none.
    let mut timed = 0usize;
    // imzML spectra typed MS1 at `ms level` 0, written at level 1 (owner decision D6).
    let mut ms_level_raised = 0usize;
    // The imaging marker's account of the stored signal: whether a continuous-mode imzML's spectra
    // all hold one m/z array (`shared_mz_axis`), and the range the writer stores over the MS1
    // spectra (`mz_range`).
    let mut shared_axis = continuous.then(imaging::SharedAxis::default);
    let mut stored_range = imaging::StoredRange::default();
    // Positioned spectra written at `ms_level` 0: not MS1 for `mz_range`, named when the key is
    // not written.
    let mut positioned_level_0 = 0usize;
    let mut ran_out = true;
    for mut entry in reader.iter() {
        if cap.is_some_and(|m| n >= m) {
            // The frame the cap cut through is not held against the reader.
            if let Some(a) = tdf_points.as_mut() {
                source_tally.add_not_handed_over(a.finish(Some(entry.id())));
            }
            ran_out = false;
            break;
        }
        if scan_lane {
            require_typed_arrays(&entry)?;
        }
        if lossless() {
            entry = without_peak_sets(entry);
        }
        if let Some(c) = thermo_centroids.as_mut() {
            c.apply(&mut entry);
        }
        // The mzPeak peaks facet requires non-decreasing m/z within a spectrum.
        if entry.has_ion_mobility_dimension() {
            // Ion mobility: re-sort via the 3D stack/unstack (keeps the mobility dimension aligned).
            if let Some(arrays) = entry.arrays.as_mut() {
                if arrays.mzs().is_ok_and(|v| !v.is_sorted()) {
                    if let Ok(sorted) = BinaryArrayMap3D::stack(arrays).and_then(|v| v.unstack()) {
                        *arrays = sorted;
                        resorted = true;
                    }
                }
            }
        } else {
            // Non-IM: SRM/SIM (and some vendor) spectra list values out of m/z order, but the mzPeak
            // peaks facet requires non-decreasing m/z. mzdata may carry the same spectrum as a
            // centroid peak set, a deconvoluted set, and/or raw arrays; the writer prefers
            // peaks > deconvoluted > arrays, so re-sort whichever is present (no-op when ordered).
            if let Some(peaks) = entry.peaks.as_mut() {
                if !peaks.iter().map(|p| p.mz).is_sorted() {
                    peaks.sort();
                    resorted = true;
                }
            }
            if let Some(peaks) = entry.deconvoluted_peaks.as_mut() {
                if !peaks.iter().map(|p| p.neutral_mass).is_sorted() {
                    peaks.sort();
                    resorted = true;
                }
            }
            if let Some(arrays) = entry.arrays.as_mut() {
                if arrays.mzs().is_ok_and(|v| !v.is_sorted()) {
                                        if arrays.sort_by_array(&ArrayType::MZArray).is_ok() {
                            resorted = true;
                        }
                }
            }
        }
        if let Some(r) = &tdf_remap {
            r.apply(entry.description_mut());
        }
        if let Some(m) = &maldi {
            m.attach(&mut entry);
        }
        // Whether the spectrum is written with a pixel position (one scan of it at least).
        let mut has_position = false;
        if scan_positions.is_some() {
            let (kept, dropped, z) = imaging::drop_invalid_positions(entry.description_mut());
            has_position = kept > 0;
            if dropped > 0 && unpositioned == 0 {
                log::warn!("spectrum {}: a scan position is not a pixel index (x and y must both be integers from 1 to 2^32 − 1); removed", entry.id());
            }
            if z > 0 && z_removed == 0 {
                log::warn!("spectrum {}: a scan's position z is not a pixel index (an integer from 1 to 2^32 − 1); z removed, x and y kept", entry.id());
            }
            (positioned, unpositioned, z_removed) = (positioned + kept, unpositioned + dropped, z_removed + z);
            extent.observe(entry.description());
        }
        // Before the TIC/BPC collector and the source tally see the spectrum.
        if is_imzml && imaging::ms_level_zero_as_one(entry.description_mut()) {
            ms_level_raised += 1;
        }
        if scan_positions.is_some() {
            // After the sort above: the arrays as the writer gets them. After the level rule above:
            // `mz_range` is over the positioned spectra the archive holds at `ms_level` 1, and an
            // imzML's level-0 MS1 spectra are among them. A spectrum written without a position
            // (it states none, or an invalid one that was removed) is no pixel and does not count.
            let ms1_range = (has_position && entry.ms_level() == 1).then_some(&mut stored_range);
            observe_stored_signal(&entry, shared_axis.as_mut(), ms1_range, !mask_off);
            positioned_level_0 += usize::from(has_position && entry.ms_level() == 0);
        }
        timed += usize::from(entry.description().acquisition.scans.iter().any(|sc| sc.start_time != 0.0));
        if let Some(g) = thermo_windows.as_mut() {
            g.apply(entry.description_mut());
        }
        if let Some(r) = source_refs.as_mut() {
            r.check_spectrum(entry.description_mut());
            r.spectrum_processing(&mut entry);
        }
        if synth_chroms {
            ms1.observe(&entry);
        }
        let counted = source_tally.observe(&entry);
        // The frame this spectrum ended, when it starts another: `source_points` is the file's
        // count, so the points the reader left out of it are added to the source side.
        if let Some(a) = tdf_points.as_mut() {
            source_tally.add_not_handed_over(a.observe(entry.id(), counted));
        }
        writer.write_spectrum(&entry)?;
        n += 1;
    }
    log::debug!("wrote {n} spectra");
    if ms_level_raised > 0 {
        log::warn!(
            "{ms_level_raised} spectra typed MS1 spectrum (MS:1000579) state ms level 0; written with ms_level 1, declared \
             as {}",
            imaging::MS_LEVEL_0_AS_1
        );
        imaging_applied.push(imaging::MS_LEVEL_0_AS_1);
    }
    if let (true, Some(a)) = (ran_out, tdf_points.as_mut()) {
        source_tally.add_not_handed_over(a.finish(None));
    }
    let out_of_window = tdf_points.as_ref().and_then(bruker_native::FramePointAccount::warning);
    if let Some(msg) = &out_of_window {
        log::warn!("{msg}; declared as {}", bruker_native::OUT_OF_WINDOW_DROPPED);
    }
    if let Some(g) = &thermo_windows {
        g.report();
    }
    if let Some(c) = &thermo_centroids {
        c.report();
    }
    // Cross-check against the source's own declared count. A reader that stops early — a truncated
    // imzML `.ibd`, a half-downloaded mzML — otherwise yields a structurally valid archive that is
    // silently missing most of its spectra, with exit code 0. Fail loudly instead: the archive is
    // not written, so a partial conversion can never be mistaken for a complete one.
    assert_source_complete_tmp(input, n, cap, &tmp)?;

    // Which spectra state a scan start time. An imaging run whose spectra do not all carry one is
    // counted in the source (`stated`, `spectra`): mzdata stores an unstated time as 0, and the
    // marker says how many are stated. Any other mzML or imzML is only asked whether one is.
    let time_counts: Option<(usize, usize)> = (scan_lane && scan_positions.is_some() && timed < n)
        .then(|| imaging::spectra_stating_time(read_path, n))
        .and_then(|counted| counted.inspect_err(|e| log::warn!("scan start times not counted in {}: {e:#}", input.display())).ok());
    let time_stated = match time_counts {
        Some((stated, _)) => stated > 0,
        None => states_scan_times(input, read_path, scan_lane, timed),
    };
    if synth_chroms && !time_stated && !ms1.is_empty() {
        log::info!(
            "no spectrum states a scan start time (MS:1000016): no TIC or base-peak chromatogram is \
             synthesized (every point would sit at time 0)"
        );
    }

    let read = std::cell::Cell::new(0usize);
    let source = chromatograms_by_index(&mut reader, read_path).map(|mut chrom| {
        read.set(read.get() + 1);
        if let Some(refs) = source_refs.as_mut() {
            refs.chromatogram_processing(&mut chrom);
        }
        chrom
    });
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, source, synth_chroms && time_stated)?;
    warn_unread_chromatograms(input, read_path, read.get());
    if let Some(r) = &source_refs {
        r.restore_scan_configurations(&mut writer);
    }

    // Fill required ms_run fields the source may have left implicit, so the index schema validates.
    // An mzML or imzML run's `startTimeStamp` mzdata could not read (no UTC offset) is kept as the
    // vendor lanes keep an unzoned clock.
    let acquisition_block = fixup_run_metadata(&mut writer, input)
        .or_else(|| mzml_start_time(&mut writer, source_refs.as_ref().and_then(|r| r.start_time_stamp()), reader_format(&reader)));
    // The `.ibd` holds an imzML's signal: listed as a source file with the SHA-1 it hashes to, after
    // the files the source lists (or the imzML itself, added above), which stay the default.
    if let Some((name, check)) = &ibd {
        let sources = &mut writer.file_description_mut().source_files;
        let id = std::iter::once("ibd".to_string())
            .chain((2u32..).map(|n| format!("ibd_{n}")))
            .find(|id| sources.iter().all(|sf| &sf.id != id))
            .expect("an unbounded sequence holds a free id");
        let mut sf = SourceFile { name: name.clone(), location: "file://".to_string(), id, ..Default::default() };
        sf.add_param(run_metadata::sha1_param(check.sha1.clone()));
        sources.push(sf);
    }

    // The imaging marker (`metadata.imaging`), once a position was written — the profile wants at
    // least one. The grid: the input's own pixel counts, raised where a position lies beyond them,
    // else the largest positions written; each change declared.
    let mut imaging_blocks: Vec<(String, serde_json::Value)> = Vec::new();
    if let Some(d) = &scan_positions {
        if unpositioned > 0 {
            log::warn!("{unpositioned} scans stated a position that is not a pixel index; their positions were removed");
            imaging_applied.push(imaging::INVALID_POSITION_DROPPED);
        }
        if z_removed > 0 {
            log::warn!("{z_removed} scans stated a position z that is not a pixel index; their z was removed, x and y kept");
            imaging_applied.push(imaging::INVALID_Z_DROPPED);
        }
        if positioned == 0 {
            if let Some(u) = &user_pixel_size {
                bail!("--pixel-size {}: no scan of {} carries a pixel position, so no grid is written: there is nothing to size", u.text(), input.display());
            }
            log::warn!("{}: no scan carries a pixel position; the archive is not marked imaging", input.display());
        } else {
            // mzdata's `FileMetadataConfig` behind the writer always holds a list, empty when the
            // input states no scan settings.
            let list = writer.scan_settings_mut().expect("the writer holds a scan settings list");
            let (omitted_grid_parameters, grid_transformations) = imaging::normalize_grid(list)?;
            imaging_applied.extend(grid_transformations);
            if !omitted_grid_parameters.is_empty() {
                imaging_blocks.push(("imaging_grid_source_parameters".into(), omitted_grid_parameters.into()));
            }
            let counts = extent.bound(list);
            imaging_applied.extend(counts);
            // `--pixel-size`, on the grid entry the counts are now in (the lanes' one rule).
            let mut user_row = None;
            if let (Some(u), Some(g)) = (&user_pixel_size, imaging::grid_mut(list)) {
                user_row = imaging::apply_user_pixel_size(g, u, "the source's scan settings")?;
            }
            if user_row.is_some() {
                imaging_applied.push(imaging::USER_SUPPLIED);
            }
            let grid = imaging::grid(list).cloned();
            // mzdata gives a scan without `MS:1000016` the start time 0, and the writer stores it
            // (a null time is a question for the core spec): the marker says which it is, and for
            // how many spectra when only some state one (`time_counts`, above).
            let time = match time_counts {
                Some((stated, spectra)) if stated > 0 && stated < spectra => {
                    format!("stated on {stated} of {spectra} spectra; the others are stored as 0")
                }
                _ if time_stated => "as stated".to_string(),
                _ => imaging::TIME_NOT_STATED.to_string(),
            };
            let mut provenance = serde_json::json!({
                "detected_from": if matches!(d, imaging::Detected::ImzML) { "imzML input" } else { "IMS:1000050/51 on the input's scans" },
                "positions": if unpositioned + z_removed > 0 {
                    "IMS:1000050/51 of each spectrum, as stated; positions that are not pixel indices removed (a z alone when only it is not)"
                } else {
                    "IMS:1000050/51 of each spectrum, as stated"
                },
                "grid": match counts {
                    Some(imaging::COUNT_FROM_POSITIONS) => "counted from the positions",
                    Some(_) => "the input's scan settings, a count that did not bound the positions set to the largest",
                    None => "the input's scan settings",
                },
                "pixel_size": if user_row.is_some() {
                    imaging::USER_SUPPLIED_PROVENANCE
                } else if imaging_block.is_some() {
                    "checked, see imaging_pixel_size"
                } else if imaging::states_pixel_size(grid.as_ref()) {
                    "as stated"
                } else {
                    "none stated"
                },
                "time": time,
            });
            // imzML: what hashing the `.ibd` against the stated checksum found, and on a mismatch
            // the hash it has (`file_description` keeps the stated one).
            if matches!(d, imaging::Detected::ImzML) {
                provenance["ibd_checksum"] = ibd.as_ref().map_or("not checked", |(_, c)| c.status()).into();
                if let Some(found) = ibd.as_ref().and_then(|(_, c)| c.found_json()) {
                    provenance["ibd_checksum_found"] = found;
                }
                provenance["ibd_uuid"] = ibd.as_ref().map_or("not checked", |(_, c)| c.uuid_status()).into();
                if let Some((_, found)) = ibd.as_ref().and_then(|(_, c)| c.uuid_mismatch()) {
                    provenance["ibd_uuid_found"] = found.into();
                }
            }
            let source = if counts.is_some() { imaging::COUNTS_OBSERVED_MAX } else { imaging::COUNTS_DECLARED };
            // A lone `IMS:1000046` gives the marker both axes only where the single-value rule
            // ran: an mzML with positions is not tested (the rule is the imzML lane's), and its lone
            // "pixel size" may be the area the term named until 2017 — 2500 µm² would be reported
            // as 2500 µm on both axes. The scan settings keep it as stated either way.
            let lone_x = if pixel_size_checked { imaging::LoneX::AlsoY } else { imaging::LoneX::XOnly };
            // How the size was settled: `--pixel-size`; the imzML rule's word on this entry; else a
            // stated size is declared and none is unknown (an mzML's untested lone x gives the
            // marker no size, and the marker says unknown of it).
            let pixel_size_source = if user_row.is_some() {
                imaging::SOURCE_USER_SUPPLIED
            } else if let Some(s) = grid.as_ref().and_then(|g| fix_sources.get(&g.id)) {
                s
            } else if imaging::states_pixel_size(grid.as_ref()) {
                imaging::SOURCE_DECLARED
            } else {
                imaging::SOURCE_UNKNOWN
            };
            if let Some(row) = user_row.take() {
                imaging_block.get_or_insert_with(|| serde_json::json!([])).as_array_mut().expect("a list of rows").push(row);
            }
            let mut block = imaging::marker_block(grid.as_ref(), source, lone_x, pixel_size_source, provenance);
            // imzML: the binary mode the header states, and on a continuous-mode file whether every
            // spectrum did hold one m/z array (owner decision D2). Converter-first keys inside the
            // marker (P4), documented in the manual's §8.
            if let Some(mode) = storage_mode {
                block["storage_mode"] = mode.into();
            }
            if let Some(axis) = &shared_axis {
                block["shared_mz_axis"] = axis.shared().into();
                if !axis.shared() {
                    log::warn!(
                        "continuous-mode imzML (IMS:1000030) whose spectra do not all hold one m/z array: {} of {} differ \
                         from the first; metadata.imaging.shared_mz_axis is false",
                        axis.differing(),
                        axis.spectra()
                    );
                }
            }
            // `{"min": …, "max": …}` over the positioned MS1 spectra (`ms_level` 1 as written),
            // absent when none holds an m/z: the imaging profile's key
            // (HUPO-PSI/mzPeak-specification#25). The stored arrays' range (owner decision D10):
            // what a reader can ask for, not the source's observed-m/z terms (the mask leaves edge
            // zero runs out). Absent, the log says so: the level-0 rule is the imzML lane's, and an
            // mzML whose MS1 spectra state level 0 (or none) is written at level 0.
            if let Some(range) = stored_range.json() {
                block["mz_range"] = range;
            } else {
                log::warn!(
                    "{}: no positioned spectrum written at ms_level 1 holds an m/z; metadata.imaging.mz_range is not written \
                     ({positioned_level_0} positioned spectra are written at ms_level 0, which the key does not count)",
                    input.display()
                );
            }
            imaging_blocks.push(("imaging".into(), block));
        }
    }
    if let Some(m) = &maldi {
        let (blocks, applied) = m.index_blocks()?;
        imaging_blocks.extend(blocks);
        imaging_applied.extend(applied);
    }
    if let Some(r) = &source_refs {
        r.warn(input);
    }

    let index_blocks: Vec<(String, serde_json::Value)> = partial_marker(input, cap, n)
        .into_iter()
        .chain(acquisition_block)
        .chain(route)
        .chain(imaging_block.map(|b| ("imaging_pixel_size".to_string(), b)))
        .chain(imaging_blocks)
        .chain(contacts_block(&contacts))
        .chain(mz_block.map(|b| ("encoding_prescan".to_string(), b)))
        .chain(std::iter::once(transformations_block(&{
            let mut applied = base_transformations(&writer);
            for t in &imaging_applied {
                declare(&mut applied, *t);
            }
            if resorted {
                declare(&mut applied, "sort-by-mz");
            }
            // The fitted grid re-encodes the centroid m/z within a bound: say so, with the bound.
            if lattice {
                declare(&mut applied, GRID_FIT_TRANSFORMATION);
            }
            if tdf_chord {
                declare(&mut applied, TDF_CHORD_TRANSFORMATION);
            }
            if out_of_window.is_some() {
                declare(&mut applied, bruker_native::OUT_OF_WINDOW_DROPPED);
            }
            applied.extend(thermo_window_transformation(thermo_windows.as_ref()));
            applied.extend(thermo_centroids.as_ref().map(thermo_centroids::VendorCentroids::transformations).unwrap_or_default());
            applied.extend(source_refs.as_ref().and_then(mzml_refs::DanglingRefs::transformation).map(str::to_string));
            applied.extend(chromatogram_transforms);
            applied
        })))
        .chain(std::iter::once(source_tally.block()))
        .collect();
    finish_archive(writer, tmp_guard, output, input, vendor, Some(AuxInputs { images, sdrf }), &index_blocks)
}

/// The per-frame point account of a TDF read through mzdata's reader
/// ([`bruker_native::FramePointAccount`]); `None` for any other reader, and, with a warning, when
/// `Frames.NumPeaks` cannot be read: the conversion goes on without the check.
fn tdf_frame_points(reader: &MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>, input: &Path) -> Option<bruker_native::FramePointAccount> {
    if !matches!(reader, MZReaderType::BrukerTDF(_)) {
        return None;
    }
    bruker_native::FramePointAccount::open(input)
        .inspect_err(|e| log::warn!("Frames.NumPeaks unreadable ({e:#}); points outside the isolation windows of a frame are not counted"))
        .ok()
}

/// `--lossless`: a spectrum without the peak sets mzdata built from its arrays, so the writer stores
/// the arrays themselves. mzdata's centroid peak set holds f64 m/z and f32 intensity in m/z order,
/// whatever the file declares: a 64-bit intensity would be narrowed and an out-of-order list
/// sorted, neither of them declared. A spectrum with no arrays keeps what it has.
fn without_peak_sets(mut spectrum: MultiLayerSpectrum) -> MultiLayerSpectrum {
    if spectrum.arrays.is_some() {
        spectrum.peaks = None;
        spectrum.deconvoluted_peaks = None;
    }
    spectrum
}

/// RAII cleanup for the sanitized copy [`sanitize_param_groups`] may write (an mzML with empty
/// `<referenceableParamGroup/>` elements rewritten). Removed on drop — success, error and
/// panic-unwind alike — so a failed conversion leaves no `mzpc-san-*.mzML` in the temp dir; before
/// this it was removed only on the success path (and never on the mzML-export path).
struct SanitizedTemp(PathBuf);

impl Drop for SanitizedTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// RAII cleanup for a transcoded-to-UTF-8 input. Holds the temp *directory* we created (for imzML
/// we also place a hardlinked/copied `.ibd` sidecar beside the temp file, so the whole dir must go)
/// and removes it on drop — covering success, conversion error, and panic-unwind exit paths alike.
/// [`msconvert_dir`] reuses it for the directory msconvert writes into.
struct TranscodeGuard {
    dir: PathBuf,
    /// The transcoded UTF-8 file to hand to mzdata, inside `dir`.
    file: PathBuf,
}

impl Drop for TranscodeGuard {
    fn drop(&mut self) {
        TmpGuard::forget_path(&self.dir);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A fresh directory under `parent` for msconvert to write `via_msconvert.mzML` into (`file`),
/// removed on every return, and on a panic by the panic hook's sweep — the release build aborts
/// without running `Drop`, and this directory sits beside the user's output holding a possibly
/// multi-GB mzML. Created exclusively, under a name no other run holds (pid, clock, attempt), and
/// never reused: the pid alone is shared by containers whose entrypoint is PID 1 writing to one
/// volume, and a directory a crashed run left behind must not hand its mzML to this run. Hidden,
/// because it sits beside the user's output.
fn msconvert_dir(parent: &Path) -> Result<TranscodeGuard> {
    // msconvert creates a missing --outdir itself; keep that for an output directory that does not exist yet.
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    for attempt in 0..100 {
        let dir = parent.join(format!(".mzpc-msconvert-{}-{stamp}-{attempt}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => {
                TmpGuard::register(&dir, true);
                return Ok(TranscodeGuard { file: dir.join("via_msconvert.mzML"), dir });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
    bail!("could not create a fresh msconvert directory under {}", parent.display())
}

/// Sniff the XML encoding declared in the first ~200 bytes. Returns the lowercased charset name from
/// `<?xml ... encoding="X"?>`, or `None` when there is no declaration. ASCII/UTF-8 inputs need no
/// transcode, so callers treat `None`/`"utf-8"`/`"ascii"` as "leave it alone".
fn sniff_xml_encoding(head: &[u8]) -> Option<String> {
    let n = head.len().min(256);
    let s = String::from_utf8_lossy(&head[..n]);
    let decl_start = s.find("<?xml")?;
    let decl = &s[decl_start..];
    let decl_end = decl.find("?>").map(|e| e + 2).unwrap_or(decl.len());
    let decl = &decl[..decl_end];
    let key = decl.find("encoding")?;
    let after = &decl[key + "encoding".len()..];
    let eq = after.find('=')?;
    let after = after[eq + 1..].trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after[1..];
    let close = rest.find(quote)?;
    Some(rest[..close].trim().to_ascii_lowercase())
}

/// True for an encoding mzdata's UTF-8-only quick-xml reader can already handle untouched.
fn is_utf8ish(enc: &str) -> bool {
    matches!(enc, "utf-8" | "utf8" | "us-ascii" | "ascii")
}

/// Decode a single-byte legacy charset to a UTF-8 `String`. ISO-8859-1/latin1 is the identity
/// codepoint map (byte 0xNN → U+00NN) and needs no table. windows-1252 differs only in 0x80–0x9F;
/// we map that block via the standard table and fall through to latin1 for everything else. Unknown
/// single-byte charsets are treated as latin1 (the common MS-imzML case), which never panics.
fn decode_single_byte(bytes: &[u8], enc: &str) -> String {
    let windows_1252_high = |b: u8| -> char {
        // 0x80..=0x9F mapping for windows-1252; 0x81/0x8D/0x8F/0x90/0x9D are undefined → U+FFFD.
        const T: [char; 32] = [
            '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
            '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
            '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
            '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
            '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
        ];
        T[(b - 0x80) as usize]
    };
    let is_1252 = enc == "windows-1252" || enc == "cp1252";
    bytes
        .iter()
        .map(|&b| {
            if is_1252 && (0x80..=0x9F).contains(&b) {
                windows_1252_high(b)
            } else {
                // latin1 (and the 0xA0..=0xFF tail of windows-1252): identity codepoint map.
                b as char
            }
        })
        .collect()
}

/// Rewrite the `encoding="X"` value in the XML declaration (first ~256 bytes of `s`) to `UTF-8`,
/// so the transcoded file is self-consistent. No-op if no declaration/encoding attr is present.
fn rewrite_encoding_decl_to_utf8(s: &str) -> String {
    let Some(decl_start) = s.find("<?xml") else { return s.to_string() };
    let head_end = s[decl_start..].find("?>").map(|e| decl_start + e + 2).unwrap_or(s.len());
    let (decl, tail) = s.split_at(head_end);
    let Some(key) = decl.find("encoding") else { return s.to_string() };
    let after = &decl[key + "encoding".len()..];
    let Some(eq_rel) = after.find('=') else { return s.to_string() };
    let val_start_rel = {
        let a = &after[eq_rel + 1..];
        let trimmed = a.trim_start();
        eq_rel + 1 + (a.len() - trimmed.len())
    };
    let val = &after[val_start_rel..];
    let Some(quote) = val.chars().next() else { return s.to_string() };
    if quote != '"' && quote != '\'' {
        return s.to_string();
    }
    let Some(close_rel) = val[1..].find(quote) else { return s.to_string() };
    // Absolute byte offsets within `decl` of the quoted value (excluding quotes).
    let abs_val = key + "encoding".len() + val_start_rel + 1;
    let abs_close = abs_val + close_rel;
    let mut out = String::with_capacity(s.len());
    out.push_str(&decl[..abs_val]);
    out.push_str("UTF-8");
    out.push_str(&decl[abs_close..]);
    out.push_str(tail);
    out
}

/// Create a temp directory or file for one conversion's private copy of its input, named
/// `<prefix>-<pid>-<n>-<name>` in the temp dir, and return its path with what `create` returned.
/// `n` counts the calls in this process, and `create` must fail on an existing path
/// (`fs::create_dir`, `create_new`), which moves on to the next `n` — so no two conversions share a
/// copy, a leftover of an earlier process with the same pid included. The name was
/// `<prefix>-<pid>-<name>` through 0.16.0: two conversions of same-named inputs in one process (the
/// in-process tests) wrote into, and removed, one copy ("writing transcoded …: Invalid argument").
fn fresh_temp<T>(prefix: &str, name: &str, create: impl Fn(&Path) -> io::Result<T>) -> Result<(PathBuf, T)> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = std::env::temp_dir();
    fs::create_dir_all(&base).with_context(|| format!("creating {}", base.display()))?;
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = base.join(format!("{prefix}-{}-{n}-{name}", std::process::id()));
        match create(&path) {
            Ok(made) => return Ok((path, made)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
    bail!("could not create a fresh {prefix} temp copy under {}", base.display())
}

/// RAII cleanup for a gunzipped input: the temp directory holding the decompressed copy goes on
/// drop, on every exit path, like [`TranscodeGuard`].
struct GunzipGuard {
    dir: PathBuf,
    /// The decompressed copy to hand to the reader, inside `dir`.
    file: PathBuf,
}

impl Drop for GunzipGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// If `input` is gzip-compressed, stream-decompress it into a throwaway temp dir and return a guard
/// whose `file` is the plain copy to hand to the reader. `Ok(None)` (zero overhead: two bytes read)
/// otherwise. Decided by the gzip MAGIC (`1f 8b`), not the extension, so a `.mzML` that is secretly
/// gzipped opens and a `.gz` that is not gzip falls through to the reader's own diagnosis.
///
/// Why a temp copy rather than mzdata's `open_gzipped_read_seek`: that constructor returns a reader
/// of a different concrete type, and every lane downstream is written against the file-backed one.
/// A copy keeps every downstream behaviour byte-identical to the uncompressed case, at the cost of
/// transient disk equal to the uncompressed size. The ORIGINAL path stays the `input` for provenance,
/// so `source_files.name` and the SHA-1 describe the `.gz` the user actually gave us.
fn gunzip_to_temp(input: &Path) -> Result<Option<GunzipGuard>> {
    let mut magic = [0u8; 2];
    let n = fs::File::open(input)
        .with_context(|| format!("opening {}", input.display()))?
        .read(&mut magic)?;
    let is_gzip = n >= 2 && magic == [0x1f, 0x8b];
    let name = input.file_name().and_then(|s| s.to_str()).unwrap_or("input.gz");
    let inner = name.strip_suffix(".gz").or_else(|| name.strip_suffix(".GZ"));
    // Nothing to do for the common case: plain content under a plain name.
    if !is_gzip && inner.is_none() {
        return Ok(None);
    }
    // The reader (mzdata) decides "gzipped" from the `.gz` EXTENSION (`is_gzipped_extension`), not
    // from the bytes. So a plain file that merely CARRIES a `.gz` name must also reach it under the
    // inner name, or it is refused with the very error this function exists to remove. In that case
    // the copy is a hardlink — free — and nothing is decompressed.
    let inner = inner.unwrap_or(name);
    if is_gzip {
        log::info!("input is gzip-compressed; decompressing to a temporary copy for the reader");
    } else {
        log::info!("input is named .gz but is not gzip; handing the reader a plain-named link to it");
    }
    let (dir, ()) = fresh_temp(".mzpc-gz", inner, |p| fs::create_dir(p))?;
    let guard = GunzipGuard { dir: dir.clone(), file: dir.join(inner) };
    if !is_gzip {
        if fs::hard_link(input, &guard.file).is_err() {
            fs::copy(input, &guard.file).with_context(|| format!("copying {}", input.display()))?;
        }
        return Ok(Some(guard));
    }
    let src = fs::File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let mut dec = flate2::read::GzDecoder::new(std::io::BufReader::new(src));
    let mut out = std::io::BufWriter::new(
        fs::File::create(&guard.file).with_context(|| format!("creating {}", guard.file.display()))?,
    );
    std::io::copy(&mut dec, &mut out).with_context(|| format!("decompressing {}", input.display()))?;
    out.flush().with_context(|| format!("flushing {}", guard.file.display()))?;
    Ok(Some(guard))
}

/// Recompute an `<indexedmzML>`'s byte-offset index after a rewrite changed byte lengths.
///
/// The UTF-8 transcode shortens the declaration (`ISO-8859-1` → `UTF-8`) and widens every high byte
/// to two, so every `<offset>` and the `<indexListOffset>` of the copy point at the wrong byte.
/// mzdata then fails to read the index, falls back to a scan that finds the spectra, and cannot
/// enumerate the chromatograms, which it reaches only through the index: they were lost with exit
/// code 0. Each `<offset idRef="…">` is recomputed from the new position of the start tag carrying
/// that id in the list its `<index name="spectrum|chromatogram">` names — mzML ids are unique only
/// within their list, so a spectrum and a chromatogram may share one — and `<indexListOffset>` from
/// the new position of `<indexList`. An id not found keeps its value, with a warning. `None` for a
/// document with no index: a plain mzML, or an imzML, whose offsets point into the `.ibd`.
fn rebuild_mzml_index(doc: &str) -> Option<String> {
    let list_at = doc
        .rmatch_indices("<indexList")
        .map(|(i, _)| i)
        .find(|&i| !doc[i..].starts_with("<indexListOffset"))?;
    // `<spectrumList` / `<chromatogramList` / `<indexList` share a prefix: the name must end there.
    let starts = |at: usize, tag: &str| doc[at + tag.len()..].starts_with(|c: char| c.is_ascii_whitespace());
    let positions = |tag: &str| {
        let mut at = std::collections::HashMap::new();
        for (i, _) in doc[..list_at].match_indices(tag).filter(|&(i, _)| starts(i, tag)) {
            let rest = &doc[i + tag.len()..list_at];
            if let Some(id) = rest.find('>').and_then(|gt| xml_attr(&rest[..gt], "id")) {
                at.insert(id, i);
            }
        }
        at
    };
    let (spectra, chromatograms) = (positions("<spectrum"), positions("<chromatogram"));
    let mut out = String::with_capacity(doc.len());
    out.push_str(&doc[..list_at]);
    let mut rest = &doc[list_at..];
    let (mut ids, mut unresolved) = (None, 0usize);
    while let Some(o) = rest.find("<offset") {
        let (Some(gt), Some(close)) = (rest[o..].find('>'), rest[o..].find("</offset>")) else { break };
        let (gt, close) = (o + gt + 1, o + close);
        // The `<index name="…">` opened since the previous offset, if any, says which list this is.
        let base = doc.len() - rest.len();
        if let Some((i, _)) = rest[..o].rmatch_indices("<index").find(|&(i, _)| starts(base + i, "<index")) {
            ids = match rest[i..o].find('>').and_then(|e| xml_attr(&rest[i..i + e], "name")) {
                Some("spectrum") => Some(&spectra),
                Some("chromatogram") => Some(&chromatograms),
                _ => None,
            };
        }
        out.push_str(&rest[..gt]);
        match xml_attr(&rest[o..gt], "idRef").and_then(|id| ids?.get(id)) {
            Some(pos) => out.push_str(&pos.to_string()),
            None => {
                unresolved += 1;
                out.push_str(&rest[gt..close]);
            }
        }
        rest = &rest[close..];
    }
    if unresolved > 0 {
        log::warn!(
            "{unresolved} offset(s) in the source index name an id no element of their list carries; \
             they keep the value the source wrote, so a reader that follows one may land elsewhere"
        );
    }
    const OPEN: &str = "<indexListOffset>";
    if let (Some(a), Some(b)) = (rest.find(OPEN), rest.find("</indexListOffset>")) {
        out.push_str(&rest[..a + OPEN.len()]);
        out.push_str(&list_at.to_string());
        rest = &rest[b..];
    }
    // ponytail: the checksum hashes the ORIGINAL bytes and mzdata never verifies it, so the reader's
    // private copy drops it rather than rehashing the whole document.
    if let (Some(a), Some(b)) = (rest.find("<fileChecksum>"), rest.find("</fileChecksum>")) {
        out.push_str(&rest[..a]);
        rest = &rest[b + "</fileChecksum>".len()..];
    }
    out.push_str(rest);
    Some(out)
}

/// The value of attribute `name` in a start tag's text, as written (entities not expanded).
fn xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    tag.match_indices(name).find_map(|(i, _)| {
        if !tag[..i].ends_with(|c: char| c.is_ascii_whitespace()) {
            return None;
        }
        let v = tag[i + name.len()..].trim_start().strip_prefix('=')?.trim_start();
        let q = v.chars().next().filter(|&c| c == '"' || c == '\'')?;
        let v = &v[1..];
        v.find(q).map(|end| &v[..end])
    })
}

/// If `input` declares a non-UTF-8 XML encoding (ISO-8859-1, latin1, windows-1252, …), transcode it
/// to UTF-8 in a throwaway temp dir and return a [`TranscodeGuard`] whose `file` is the path to hand
/// to mzdata. Returns `Ok(None)` (zero overhead) for UTF-8/ASCII inputs or inputs with no XML
/// declaration. The transcode changes byte lengths, so an `<indexedmzML>` gets its offset index
/// rebuilt for the copy ([`rebuild_mzml_index`]). For an imzML, the binary sidecar `<stem>.ibd` is
/// hardlinked (or copied across filesystems) beside the temp under the SAME basename so mzdata
/// finds it and the UUID matches.
fn transcode_to_utf8(input: &Path) -> Result<Option<TranscodeGuard>> {
    // Sniff only the first chunk — enough for the XML declaration, no full read for the common case.
    let mut f = fs::File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let mut head = [0u8; 256];
    let n = f.read(&mut head)?;
    let enc = match sniff_xml_encoding(&head[..n]) {
        Some(e) if !is_utf8ish(&e) => e,
        _ => return Ok(None), // UTF-8/ASCII or no declaration: leave it alone, zero overhead.
    };
    log::info!("input declares {enc} XML encoding; transcoding to UTF-8 for the reader");

    // Read the whole file and transcode. Legacy MS XML files are single-byte charsets. Scoped so the
    // raw bytes and the pre-rewrite copy are freed before the index rebuild makes one more.
    let utf8 = {
        let raw = fs::read(input).with_context(|| format!("reading {}", input.display()))?;
        rewrite_encoding_decl_to_utf8(&decode_single_byte(&raw, &enc))
    };
    let utf8 = rebuild_mzml_index(&utf8).unwrap_or(utf8);

    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
    let ext = input.extension().and_then(|s| s.to_str()).unwrap_or("xml");
    let (dir, ()) = fresh_temp(".mzpc-utf8", stem, |p| fs::create_dir(p))?;
    let guard = TranscodeGuard { dir: dir.clone(), file: dir.join(format!("{stem}.{ext}")) };
    fs::write(&guard.file, utf8.as_bytes())
        .with_context(|| format!("writing transcoded {}", guard.file.display()))?;

    // imzML needs its `.ibd` sidecar next to the file under the same basename (and matching UUID).
    if ext.eq_ignore_ascii_case("imzml") {
        link_ibd_beside(input, &dir, stem)?;
    }
    Ok(Some(guard))
}

/// Put the `.ibd` of the imzML `input` into `dir` as `<stem>.ibd`, where mzdata looks for the
/// sidecar of a private copy of the imzML: a hardlink — free on the same filesystem — else a copy.
/// Nothing when `input` has no `.ibd`; the reader then says so.
fn link_ibd_beside(input: &Path, dir: &Path, stem: &str) -> Result<()> {
    let Some(ibd_src) = imaging::ibd_beside(input) else { return Ok(()) };
    let ibd_dst = dir.join(format!("{stem}.ibd"));
    if fs::hard_link(&ibd_src, &ibd_dst).is_err() {
        fs::copy(&ibd_src, &ibd_dst).with_context(|| format!("copying sidecar {}", ibd_src.display()))?;
    }
    Ok(())
}

/// If the imzML `input` types a binary array with the imaging vocabulary's obsolete integer terms
/// (`IMS:1000141` "32-bit integer", `IMS:1000142` "64-bit integer"), write a private copy naming the
/// PSI-MS terms they were obsoleted for (`MS:1000519` / `MS:1000522`) and return a guard whose
/// `file` is the path to hand to mzdata, the `.ibd` linked beside it. `Ok(None)` for any other
/// input: one streamed search of the text, nothing copied. mzdata 0.67.1 maps only the PSI-MS terms
/// to a data type, so such an array stayed untyped and the writer panicked on it through 0.16.0
/// (`imaging::replace_obsolete_integer_terms`). `declared` ends the warning: where the archive
/// says so.
fn replace_obsolete_integer_terms(input: &Path, declared: &str) -> Result<Option<TranscodeGuard>> {
    let ext = input.extension().and_then(|s| s.to_str()).unwrap_or("");
    if !ext.eq_ignore_ascii_case("imzml") {
        return Ok(None);
    }
    let mentioned = imaging::file_mentions(input, imaging::OBSOLETE_INTEGER_ACCESSIONS)
        .with_context(|| format!("reading {}", input.display()))?;
    if !mentioned.contains(&true) {
        return Ok(None);
    }
    // ponytail: the text is read whole, as the UTF-8 transcode reads it; stream it if an imzML
    // using these terms ever outgrows RAM.
    let text = fs::read(input).with_context(|| format!("reading {}", input.display()))?;
    let Some(text) = imaging::replace_obsolete_integer_terms(&text) else { return Ok(None) };
    log::warn!(
        "imzML types a binary array with the obsolete IMS:1000141/142 (32-/64-bit integer); read as \
         MS:1000519/MS:1000522, the terms that replaced them{declared}"
    );
    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
    let (dir, ()) = fresh_temp(".mzpc-ims", stem, |p| fs::create_dir(p))?;
    let guard = TranscodeGuard { dir: dir.clone(), file: dir.join(format!("{stem}.{ext}")) };
    fs::write(&guard.file, text).with_context(|| format!("writing {}", guard.file.display()))?;
    link_ibd_beside(input, &dir, stem)?;
    Ok(Some(guard))
}

/// Give mzdata unrecognized CV bindings as reversible user parameters. Only a source that
/// declares a namespace mzdata cannot model needs a transformed input copy.
fn preserve_literal_mzml_cv(input: &Path) -> Result<Option<TranscodeGuard>> {
    use quick_xml::events::{BytesStart, Event};
    use mzpeak_prototyping::param::{LiteralCvParam, parse_curie};

    let ext = input.extension().and_then(|s| s.to_str()).unwrap_or("");
    if !ext.eq_ignore_ascii_case("mzml") && !ext.eq_ignore_ascii_case("imzml") {
        return Ok(None);
    }
    let attribute = |element: &BytesStart<'_>, key: &[u8]| {
        element.attributes().flatten().find(|attr| attr.key.as_ref() == key)
            .and_then(|a| a.unescape_value().ok().map(|v| v.into_owned()))
    };
    let mut source = quick_xml::Reader::from_reader(BufReader::new(fs::File::open(input)?));
    let mut buf = Vec::new();
    let mut foreign = false;
    loop {
        match source.read_event_into(&mut buf)? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == b"cv" => {
                foreign |= attribute(&e, b"id").is_some_and(|id| {
                    id != "MZP" && parse_curie(&format!("{id}:1")).is_err()
                });
            }
            Event::End(e) if e.name().as_ref() == b"cvList" => break,
            Event::Start(e) if e.name().as_ref() == b"run" => break,
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if !foreign {
        return Ok(None);
    }
    // The offsets of an indexed source must be regenerated after replacing its parameters.
    // Reuse the input-normalization lane's index repair for this uncommon private copy.
    let mut source = quick_xml::Reader::from_reader(BufReader::new(fs::File::open(input)?));
    let mut output = quick_xml::Writer::new(Vec::new());
    let mut replaced = 0;
    let mut end_cv = false;
    loop {
        let event = source.read_event_into(&mut buf)?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref() == b"cvParam" => {
                let accession = attribute(e, b"accession");
                let unit = attribute(e, b"unitAccession");
                if LiteralCvParam::unsupported(accession.as_deref(), unit.as_deref()) {
                    let literal = LiteralCvParam { name: attribute(e, b"name").unwrap_or_default(), accession, unit };
                    let name = literal.encode_name();
                    let value = attribute(e, b"value").unwrap_or_default();
                    let mut user = BytesStart::new("userParam");
                    user.push_attribute(("name", name.as_str()));
                    user.push_attribute(("value", value.as_str()));
                    output.write_event(Event::Empty(user))?;
                    replaced += 1;
                    end_cv = matches!(event, Event::Start(_));
                } else {
                    output.write_event(event)?;
                }
            }
            Event::End(ref e) if end_cv && e.name().as_ref() == b"cvParam" => end_cv = false,
            Event::Eof => break,
            other => output.write_event(other)?,
        }
        buf.clear();
    }
    if replaced == 0 {
        return Ok(None);
    }
    let xml = String::from_utf8(output.into_inner())?;
    let xml = rebuild_mzml_index(&xml).unwrap_or(xml);
    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
    let (dir, ()) = fresh_temp(".mzpc-cv", stem, |p| fs::create_dir(p))?;
    let guard = TranscodeGuard { dir: dir.clone(), file: dir.join(format!("{stem}.{ext}")) };
    fs::write(&guard.file, xml)?;
    if ext.eq_ignore_ascii_case("imzml") {
        link_ibd_beside(input, &dir, stem)?;
    }
    log::info!("preserved {replaced} literal controlled-vocabulary parameter(s)");
    Ok(Some(guard))
}

/// Cross-check spectra written against the source's own declared count.
///
/// A reader that stops early — a truncated imzML `.ibd`, a half-downloaded mzML — otherwise yields a
/// structurally valid archive that is silently missing most of its spectra, with exit code 0. Fail
/// loudly instead: the caller has not renamed its temp file yet, so a partial conversion can never
/// be mistaken for a complete one. `cap` is `MZPC_MAX_SPECTRA`, which deliberately truncates, so a
/// capped run skips the check.
fn assert_source_complete_tmp(
    input: &Path,
    written: usize,
    cap: Option<usize>,
    tmp: &Path,
) -> Result<()> {
    let r = assert_source_complete(input, written, cap);
    if r.is_err() {
        // The half-written archive is worthless and confusing sitting next to the intended output.
        let _ = fs::remove_file(tmp);
    }
    r
}

fn assert_source_complete(input: &Path, written: usize, cap: Option<usize>) -> Result<()> {
    if cap.is_some() {
        return Ok(());
    }
    let Some(declared) = declared_spectrum_count(input) else {
        return Ok(());
    };
    if declared != written as u64 {
        bail!(
            "{}: source declares {declared} spectra but only {written} were read ({:.1}%). \
             The input is incomplete — for imzML check that the `.ibd` sidecar is fully downloaded \
             (it holds all the signal; the .imzML is only metadata). Refusing to write a partial \
             output.",
            input.display(),
            100.0 * written as f64 / declared.max(1) as f64,
        );
    }
    Ok(())
}

/// Refuse to read an archive written with the removed per-scan TOF delta encoding, from its index's
/// `ims_calibration` block (`None` when it has none).
///
/// Releases up to v0.7.2 could emit `ims_calibration.tof_encoding = "per-scan-delta"`, but no reader
/// (ours or the reference one) ever cumulatively summed those deltas — only the first bin of each
/// mobility scan decodes correctly and the rest square to nonsense m/z. The encoding is gone from the
/// writer; this stops an old archive from silently producing wrong masses. Reconvert from the `.d`.
/// Each `.mzpeak` input lane passes the block from the index it has parsed: this check used to open
/// the archive and parse its index once more.
fn reject_legacy_tof_delta(input: &Path, ims_calibration: Option<&serde_json::Value>) -> Result<()> {
    let enc = ims_calibration.and_then(|c| c.get("tof_encoding")).and_then(|e| e.as_str());
    if enc == Some("per-scan-delta") {
        bail!(
            "{} was written with the removed `per-scan-delta` TOF encoding, which no reader decodes \
             correctly (deltas were never cumulatively summed, so every m/z after the first in a \
             mobility scan is wrong). Reconvert from the original Bruker `.d` with this version.",
            input.display()
        );
    }
    Ok(())
}

/// The spectrum count an XML source declares in `<spectrumList count="N">`.
///
/// Only meaningful for mzML/imzML, where the count is authoritative. Returns `None` when the input
/// is another format, the attribute is absent, or the header cannot be read — callers treat that as
/// "no cross-check available" rather than as a failure.
fn declared_spectrum_count(input: &Path) -> Option<u64> {
    let ext = input.extension()?.to_string_lossy().to_ascii_lowercase();
    if ext != "mzml" && ext != "imzml" {
        return None;
    }
    // The attribute lives in the header; read a bounded prefix rather than the whole file (these
    // run to hundreds of MB).
    let mut f = fs::File::open(input).ok()?;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let n = std::io::Read::read(&mut f, &mut buf).ok()?;
    let head = String::from_utf8_lossy(&buf[..n]);
    count_attr(&head[head.find("<spectrumList")?..])
}

/// The first `count="N"` in `text`, which starts at a `<…List` start tag.
fn count_attr(text: &str) -> Option<u64> {
    let c = text.find("count=")? + "count=".len();
    let rest = &text[c..];
    let q = rest.chars().next()?;
    let rest = &rest[q.len_utf8()..];
    let end = rest.find(q)?;
    rest[..end].trim().parse().ok()
}

/// Where an mzML's `<chromatogramList` starts, and the count its `count` attribute declares.
///
/// The list follows every spectrum, so it is searched for backwards from the end, a chunk at a
/// time, and only as far back as `</spectrumList>`: a read or two for a spectrum-bearing file
/// however large, with or without the list, and the whole file only when the chromatograms ARE the
/// file. `None` for another format, or when the list is absent or unreadable.
fn chromatogram_list_tag(path: &Path) -> Option<(u64, Option<u64>)> {
    const NEEDLE: &[u8] = b"<chromatogramList";
    const SPECTRA_END: &[u8] = b"</spectrumList>";
    const CHUNK: u64 = 1 << 20;
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mzML")) {
        return None;
    }
    let mut f = fs::File::open(path).ok()?;
    let mut end = f.metadata().ok()?.len();
    let mut buf = Vec::new();
    loop {
        let start = end.saturating_sub(CHUNK);
        buf.resize((end - start) as usize, 0);
        f.seek(SeekFrom::Start(start)).ok()?;
        f.read_exact(&mut buf).ok()?;
        let spectra_end = buf.windows(SPECTRA_END.len()).rposition(|w| w == SPECTRA_END);
        let from = spectra_end.unwrap_or(0);
        if let Some(i) = buf[from..].windows(NEEDLE.len()).rposition(|w| w == NEEDLE) {
            let at = start + (from + i) as u64;
            let mut tag = [0u8; 256];
            f.seek(SeekFrom::Start(at)).ok()?;
            let n = f.read(&mut tag).ok()?;
            return Some((at, count_attr(&String::from_utf8_lossy(&tag[..n]))));
        }
        // Past the end of the spectrum list there is nothing left the list could follow.
        if start == 0 || spectra_end.is_some() {
            return None;
        }
        // Overlap by one byte short of the needle, so a needle the boundary cuts in two is still seen.
        end = start + NEEDLE.len() as u64 - 1;
    }
}

/// The chromatogram count an mzML declares in `<chromatogramList count="N">`.
fn declared_chromatogram_count(path: &Path) -> Option<u64> {
    chromatogram_list_tag(path)?.1
}

/// What a scan of an mzML's `<chromatogramList>` found ([`scan_chromatogram_index`]).
struct ChromatogramScan {
    /// Every `<chromatogram>` mzdata can parse, in document order, keyed as mzdata keys its index.
    index: mzdata::io::OffsetIndex,
    /// Ids that occur more than once.
    repeated: Vec<String>,
    /// Ids of the elements left out because their `index` attribute is not an integer.
    unparseable: Vec<String>,
    /// Why the scan ended before the list did, where the XML is not well-formed (a truncated file):
    /// the elements before that point are indexed.
    stopped: Option<String>,
}

/// Index every `<chromatogram>` of the `<chromatogramList>` that starts at byte `list_at`, with the
/// tokenizer and attribute decoding mzdata reads the elements with (quick-xml): a comment, a CDATA
/// section or an escaped `&lt;chromatogram` in an attribute value is never taken for an element.
///
/// It starts AT the list, never at byte 0 or at the last spectrum. That reads the chromatograms and
/// nothing before them, however many gigabytes of spectra there are; it never meets the dangling
/// `</spectrumList>` quick-xml refuses in a scan begun inside the spectrum list; and a byte-order
/// mark cannot skew it (quick-xml reads past one without counting it, so a scan from byte 0 records
/// every offset three bytes early). A mis-closed element does not end the scan: mzdata then fails to
/// parse that one chromatogram and reads the rest. XML that stops being well-formed does, keeping the
/// elements found before it.
///
/// An element whose `index` attribute is not an integer is left out, because mzdata `expect`s that
/// attribute and this binary aborts on panic. A repeated id is kept under a key no document can
/// contain (`\0` is not an XML character), so every element stays readable; the index mzdata builds
/// keeps one position per id, and the other element's data is gone.
fn scan_chromatogram_index(path: &Path, list_at: u64) -> io::Result<ChromatogramScan> {
    use quick_xml::events::Event;
    let mut file = BufReader::new(fs::File::open(path)?);
    file.seek(SeekFrom::Start(list_at))?;
    let mut xml = quick_xml::Reader::from_reader(file);
    let config = xml.config_mut();
    config.trim_text(true);
    config.check_end_names = false;
    config.allow_unmatched_ends = true;
    let mut scan = ChromatogramScan {
        index: mzdata::io::OffsetIndex::new("chromatogram".to_string()),
        repeated: Vec::new(),
        unparseable: Vec::new(),
        stopped: None,
    };
    let mut buf = Vec::new();
    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(tag)) if tag.name().as_ref() == b"chromatogram" => {
                // mzdata's own arithmetic (`build_spectrum_index`): back from the position after `>`
                // over the tag's bytes and its two angle brackets.
                let at = list_at + xml.buffer_position() - tag.len() as u64 - 2;
                let (mut id, mut index_ok) = (String::new(), true);
                for attr in tag.attributes().flatten() {
                    match attr.key.as_ref() {
                        // mzdata decodes an id that is not UTF-8 as Latin-1. A key only has to be
                        // unique: mzdata takes the id itself from the element it parses.
                        b"id" => {
                            id = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map(|v| v.into_owned())
                                .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned())
                        }
                        b"index" => index_ok = String::from_utf8_lossy(&attr.value).parse::<usize>().is_ok(),
                        _ => {}
                    }
                }
                if !index_ok {
                    scan.unparseable.push(id);
                } else if scan.index.get(&id).is_some() {
                    let key = format!("{id}\u{0}{}", scan.index.len());
                    scan.repeated.push(id);
                    scan.index.insert(key, at);
                } else {
                    scan.index.insert(id, at);
                }
            }
            Ok(Event::End(tag)) if matches!(tag.name().as_ref(), b"chromatogramList" | b"run") => break,
            Ok(Event::Eof) => break,
            Err(e) => {
                scan.stopped = Some(e.to_string());
                break;
            }
            _ => {}
        }
        buf.clear();
    }
    scan.index.init = true;
    Ok(scan)
}

/// Give mzdata a chromatogram index that reaches every chromatogram of an mzML. mzdata reads an
/// mzML's chromatograms only through the `<indexList>` of an `<indexedmzML>`, so a plain `<mzML>`
/// yielded none (614 chromatograms over 68 corpus archives, SRM and device traces among them), and
/// so did an index that misses: a stale `<indexListOffset>` discards the whole index, and a stale
/// offset read the wrong bytes, with no warning in the mzPeak lanes. Synthesized TIC/BPC took their
/// place, exit 0.
///
/// The list is scanned ([`scan_chromatogram_index`]) and compared with the index mzdata read, which
/// stays when it names the same elements: the same ids in the same order, each offset at the scanned
/// one or at whitespace before it (ThermoRawFileParser and mzdata's own writer record the
/// indentation). Otherwise the scanned index replaces it. `input` names the file in messages;
/// `read_path` is the file mzdata opened, a decompressed or transcoded copy where there is one.
fn recover_chromatogram_index(
    reader: &mut MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    input: &Path,
    read_path: &Path,
) {
    let MZReaderType::MzML(mzml) = reader else { return };
    let Some((list_at, declared)) = chromatogram_list_tag(read_path) else { return };
    let scan = match scan_chromatogram_index(read_path, list_at) {
        Ok(scan) => scan,
        Err(e) => {
            log::warn!(
                "{}: its chromatogramList could not be read ({e}); chromatograms are read through its own index",
                input.display()
            );
            return;
        }
    };
    let found = scan.index.len() + scan.unparseable.len();
    if let Some(why) = &scan.stopped {
        log::warn!(
            "{}: its chromatogramList is not well-formed after {found} chromatograms ({why}); those are read",
            input.display()
        );
    }
    // A streaming writer that never learned the count writes 0 (OpenMS's consumer does).
    if let Some(declared) = declared.filter(|&d| found as u64 > d) {
        log::warn!("{}: its chromatogramList declares {declared} chromatograms but holds {found}; all are read", input.display());
    }
    for id in &scan.repeated {
        log::warn!(
            "{}: chromatogram id {id:?} occurs more than once; every element is stored, but an mzML written from it indexes the id once",
            input.display()
        );
    }
    for id in &scan.unparseable {
        log::warn!("{}: chromatogram {id:?} is left out: its `index` attribute is not an integer", input.display());
    }
    if scan.index.is_empty() || same_elements(read_path, &mzml.chromatogram_index, &scan.index) {
        return;
    }
    // A scan that finds fewer elements than the index lists (the byte search took a
    // `<chromatogramList` in a comment inside the list for its start) must not take away what the
    // index reached. An element left out for its `index` attribute counts as found: mzdata would
    // abort on it.
    if found < mzml.chromatogram_index.len() {
        log::warn!(
            "{}: a scan of its chromatogramList found {found} of the {} chromatograms its index lists; the index is kept",
            input.display(),
            mzml.chromatogram_index.len()
        );
        return;
    }
    log::info!(
        "{}: {} chromatograms located by scanning its chromatogramList (its index gave {})",
        input.display(),
        scan.index.len(),
        mzml.chromatogram_index.len()
    );
    *mzml.chromatogram_index = scan.index;
}

/// Whether `read` names the elements `scanned` found: the same keys in the same order, each offset
/// at the scanned one or at nothing but whitespace before it.
fn same_elements(path: &Path, read: &mzdata::io::OffsetIndex, scanned: &mzdata::io::OffsetIndex) -> bool {
    if read.len() != scanned.len() {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else { return false };
    read.offsets.iter().zip(&scanned.offsets).all(|((read_id, &from), (id, &to))| {
        if read_id != id || from > to || to - from > 256 {
            return false;
        }
        let mut gap = vec![0u8; (to - from) as usize];
        file.seek(SeekFrom::Start(from)).is_ok() && file.read_exact(&mut gap).is_ok() && gap.iter().all(u8::is_ascii_whitespace)
    })
}

/// A reader's chromatograms, each read by its position in the index. `iter_chromatograms` ends at
/// the first chromatogram that does not parse, and every readable one after it went with it.
///
/// An mzML chromatogram whose `intensity array` comes back with no unit is looked up in the source
/// (`read_path`, the file mzdata opened): mzdata reads a unit it has no `Unit` for as
/// `Unit::Unknown`, and an array in bar or in millilitres per minute was then stored and exported
/// as detector counts, with nothing said. The accession the element states is noted as the
/// chromatogram parameter [`INTENSITY_ARRAY_UNIT`], which [`unit_keeping_chromatogram_arrays`]
/// acts on. An array that states no unit, and any other format's, is left as read.
fn chromatograms_by_index<'a>(
    reader: &'a mut MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    read_path: &'a Path,
) -> impl Iterator<Item = Chromatogram> + 'a {
    chromatograms_by_index_noting(reader, read_path, true)
}

/// [`chromatograms_by_index`]; `warn` is whether a unit read back from the source is reported (the
/// schema sampling reads the first chromatograms a second time, and says nothing).
fn chromatograms_by_index_noting<'a>(
    reader: &'a mut MZReaderType<fs::File, CentroidPeak, DeconvolutedPeak>,
    read_path: &'a Path,
    warn: bool,
) -> impl Iterator<Item = Chromatogram> + 'a {
    use mzdata::prelude::ChromatogramSource;
    let n = reader.count_chromatograms();
    let mut source: Option<BufReader<fs::File>> = None;
    let mut warn = warn;
    (0..n).filter_map(move |i| {
        let mut chrom = reader.get_chromatogram_by_index(i)?;
        let unread = chrom.arrays.get(&ArrayType::IntensityArray).is_some_and(|a| a.unit == Unit::Unknown)
            && !chrom.params().iter().any(|p| !p.is_controlled() && p.name == INTENSITY_ARRAY_UNIT);
        if let (true, MZReaderType::MzML(mzml)) = (unread, &*reader) {
            let at = mzml.chromatogram_index.get_index(i).map(|(_, offset)| offset);
            if source.is_none() {
                source = fs::File::open(read_path).ok().map(BufReader::new);
            }
            if let Some(accession) = at.zip(source.as_mut()).and_then(|(at, f)| stated_intensity_unit(f, at)) {
                if std::mem::take(&mut warn) {
                    log::warn!(
                        "chromatogram {:?}: its intensity array is in a unit mzdata does not know ({accession}); \
                         kept as the chromatogram parameter `{INTENSITY_ARRAY_UNIT}` (said once, for the first)",
                        chrom.id()
                    );
                }
                chrom.description_mut().add_param(Param::new_key_value(INTENSITY_ARRAY_UNIT, mzdata::params::Value::String(accession)));
            }
        }
        Some(chrom)
    })
}

/// The `unitAccession` the `intensity array` (MS:1000515) of the `<chromatogram>` at byte `at`
/// states, when mzdata has no `Unit` for it; `None` when the array states none, or one mzdata reads.
/// One element is read, with the tokenizer mzdata reads it with.
fn stated_intensity_unit(source: &mut BufReader<fs::File>, at: u64) -> Option<String> {
    use quick_xml::events::Event;
    source.seek(SeekFrom::Start(at)).ok()?;
    let mut xml = quick_xml::Reader::from_reader(source);
    let config = xml.config_mut();
    config.check_end_names = false;
    config.allow_unmatched_ends = true;
    let mut buf = Vec::new();
    loop {
        match xml.read_event_into(&mut buf).ok()? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == b"cvParam" => {
                let attr = |key: &[u8]| {
                    e.attributes().flatten().find(|a| a.key.as_ref() == key).map(|a| String::from_utf8_lossy(&a.value).trim().to_string())
                };
                if attr(b"accession").as_deref() == Some("MS:1000515") {
                    return attr(b"unitAccession").filter(|u| !u.is_empty() && Unit::from_accession(u) == Unit::Unknown);
                }
            }
            Event::End(e) if matches!(e.name().as_ref(), b"chromatogram" | b"chromatogramList" | b"run") => return None,
            Event::Eof => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Warn when fewer chromatograms were read than the source's `<chromatogramList count>` declares,
/// rather than writing an output that quietly lacks them. TIC/BPC synthesis hides the loss of anything
/// else: SIM/SRM traces are exactly what does not come back. Once [`recover_chromatogram_index`] has
/// checked the index, a chromatogram is missing only when its element does not parse or was left out,
/// and the scan names a left-out one.
fn warn_unread_chromatograms(input: &Path, read_path: &Path, got: usize) {
    let Some(declared) = declared_chromatogram_count(read_path) else { return };
    if got as u64 >= declared {
        return;
    }
    log::warn!(
        "{}: the source declares {declared} chromatograms but only {got} could be read. The rest, SIM/SRM \
         traces included, are NOT carried into the output, and synthesized TIC/BPC do not replace them.",
        input.display()
    );
}

/// Work around an mzdata defect: it `panic!`s when a `<referenceableParamGroupRef>` points at an
/// empty self-closing `<referenceableParamGroup id="…"/>` (which it never registers). Such groups
/// are valid mzML and ProteomeDiscoverer emits them. If the input's header contains that pattern,
/// write a sanitized copy where each empty group is rewritten as an explicit open/close pair and
/// return its path; otherwise return None (convert the original in place). Only the small pre-
/// `<spectrumList>` header is rewritten; the bulk of the file is streamed through verbatim.
///
/// The header grows, so an `<indexedmzML>`'s offsets are shifted by the same delta: left stale,
/// mzdata cannot read the index, falls back to a scan that finds only spectra, and loses every
/// chromatogram with exit code 0.
fn sanitize_param_groups(input: &Path) -> Result<Option<PathBuf>> {
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !ext.eq_ignore_ascii_case("mzml") {
        return Ok(None);
    }
    let mut f = BufReader::new(fs::File::open(input)?);
    // Read the header (everything before <spectrumList); the empty group + its list live here.
    let marker = b"<spectrumList";
    let mut head: Vec<u8> = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        let nread = f.read(&mut buf)?;
        if nread == 0 {
            break;
        }
        head.extend_from_slice(&buf[..nread]);
        if find_subslice(&head, marker).is_some() || head.len() > 32 * 1024 * 1024 {
            break;
        }
    }
    // The header never reaches into the index, even in a file with no <spectrumList>, so every
    // indexed element lies past the rewrite and moves by the same delta.
    let index_at = index_list_start(input);
    let split = find_subslice(&head, marker)
        .unwrap_or(head.len())
        .min(index_at.map_or(usize::MAX, |at| at as usize));
    let header = match std::str::from_utf8(&head[..split]) {
        Ok(s) => s,
        Err(_) => return Ok(None), // binary in header region: leave it alone
    };
    if !header.contains("<referenceableParamGroup id=") {
        return Ok(None);
    }
    let fixed = expand_empty_param_groups(header);
    if fixed == header {
        return Ok(None);
    }
    let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("input");
    let (temp, file) = fresh_temp("mzpc-san", &format!("{stem}.mzML"), |p| {
        fs::OpenOptions::new().write(true).create_new(true).open(p)
    })?;
    let mut out = BufWriter::new(file);
    out.write_all(fixed.as_bytes())?;
    f.seek(SeekFrom::Start(split as u64))?;
    match index_at {
        Some(at) => {
            io::copy(&mut f.by_ref().take(at - split as u64), &mut out)?; // the body, verbatim
            // ponytail: the index tail is read whole, tens of bytes per spectrum (mzdata holds the
            // parsed index in memory anyway); stream it if a file's index ever outgrows RAM.
            let mut tail = Vec::new();
            f.read_to_end(&mut tail)?;
            out.write_all(&shift_index_tail(tail, (fixed.len() - header.len()) as u64))?;
        }
        None => {
            io::copy(&mut f, &mut out)?; // the rest of the file, verbatim
        }
    }
    out.flush()?;
    log::debug!("sanitized empty referenceableParamGroup(s) into {}", temp.display());
    Ok(Some(temp))
}

/// Rewrite every empty self-closing `<referenceableParamGroup id="…"/>` as `<… ></…>`. Leaves
/// `<referenceableParamGroupRef …/>` (a different element) and non-empty groups untouched.
fn expand_empty_param_groups(header: &str) -> String {
    const NEEDLE: &str = "<referenceableParamGroup id=";
    let mut out = String::with_capacity(header.len() + 64);
    let mut rest = header;
    while let Some(pos) = rest.find(NEEDLE) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find('>') {
            Some(end) => {
                let tag = &after[..=end];
                if tag.ends_with("/>") {
                    out.push_str(&tag[..tag.len() - 2]);
                    out.push_str("></referenceableParamGroup>");
                } else {
                    out.push_str(tag);
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(after);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Where an `<indexedmzML>`'s `<indexList>` starts, when its `<indexListOffset>` says so truthfully.
/// `None` for a plain mzML, and for an index already stale, which no shift repairs.
fn index_list_start(input: &Path) -> Option<u64> {
    let mut f = fs::File::open(input).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut end = Vec::new();
    f.read_to_end(&mut end).ok()?;
    let end = String::from_utf8_lossy(&end);
    let value = &end[end.rfind("<indexListOffset>")? + "<indexListOffset>".len()..];
    let at: u64 = value[..value.find('<')?].trim().parse().ok()?;
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut tag = [0u8; 11];
    f.read_exact(&mut tag).ok()?;
    (tag.starts_with(b"<indexList") && (tag[10] == b'>' || tag[10].is_ascii_whitespace())).then_some(at)
}

/// Shift every byte position an `<indexedmzML>` tail (from `<indexList` on) states by `delta`: each
/// `<offset>` and the `<indexListOffset>`, the only numeric text there. The `<fileChecksum>` is
/// dropped: it hashes the original bytes and mzdata never verifies it.
fn shift_index_tail(mut tail: Vec<u8>, delta: u64) -> Vec<u8> {
    if let (Some(a), Some(b)) = (find_subslice(&tail, b"<fileChecksum>"), find_subslice(&tail, b"</fileChecksum>")) {
        if a < b {
            tail.drain(a..b + b"</fileChecksum>".len());
        }
    }
    let mut out = Vec::with_capacity(tail.len() + 64);
    let mut rest = &tail[..];
    while let Some(close) = find_subslice(rest, b"</") {
        let text = rest[..close].iter().rposition(|&b| b == b'>').map_or(0, |gt| gt + 1);
        match std::str::from_utf8(&rest[text..close]).ok().and_then(|s| s.trim().parse::<u64>().ok()) {
            Some(n) => {
                out.extend_from_slice(&rest[..text]);
                out.extend_from_slice((n + delta).to_string().as_bytes());
            }
            None => out.extend_from_slice(&rest[..close]),
        }
        out.extend_from_slice(b"</");
        rest = &rest[close + 2..];
    }
    out.extend_from_slice(rest);
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Convert a Bruker TDF `.d` to an IN-ARCHIVE ims-compact mzPeak (Track 1): spectra_peaks carries
/// integer `tof` instead of f64 m/z, with the TOF→m/z calibration in the index `ims_calibration`
/// block. Half the m/z bytes (i32 vs f64) + exact integer grid; readers reconstruct
/// `(a+b·tof)²`. Vendor embedding still applies.
/// Shared ims-compact archive writer: builds the `point` peaks-facet schema (integer `tof` +
/// intensity + ion mobility), streams `n_total` frames through the `spectrum` closure, and writes
/// the `ims_calibration` index. Used by BOTH the native timsrust path and the Bruker-SDK path —
/// they yield the same integer-tof `MultiLayerSpectrum`, just from different decoders. `model_a/b`
/// are the `m/z = (a + b·tof)²` coefficients.
// Live on Windows/Linux (the SDK reader path); dead on macOS where that path is cfg'd out.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn write_ims_compact_archive<F>(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    model_a: f64,
    model_b: f64,
    chord_source: &'static str,
    n_total: usize,
    chunk_width: f64,
    mobility_grid: bool,
    mz_summary: bruker_native::MzModelSummary,
    frame_sort: Option<&std::sync::atomic::AtomicUsize>,
    spectrum: F,
) -> Result<()>
where
    F: FnMut(usize, bool) -> Result<MultiLayerSpectrum>,
{
    // Serial driver: SDK reader is !Send/!Sync, so its decode must stay single-threaded. The unused
    // `Parallel` arm is pinned to a fn-pointer type so inference has a concrete `P`.
    type ParPlaceholder = fn(usize, bool) -> Result<MultiLayerSpectrum>;
    write_ims_compact_archive_impl::<F, ParPlaceholder>(
        input, output, zstd_level, vendor, synth_chroms, model_a, model_b, chord_source, n_total,
        chunk_width, mobility_grid, mz_summary, frame_sort, Driver::Serial(spectrum),
    )
}

/// #19: native (timsrust) ims-compact with PARALLEL frame decode. Identical output to the serial
/// path (writes in strict index order); only the decode is fanned across cores. The closure must be
/// `Fn + Sync` (timsrust's mmap-backed reader is thread-safe random access).
fn write_ims_compact_archive_parallel<F>(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    model_a: f64,
    model_b: f64,
    chord_source: &'static str,
    n_total: usize,
    chunk_width: f64,
    mobility_grid: bool,
    mz_summary: bruker_native::MzModelSummary,
    frame_sort: Option<&std::sync::atomic::AtomicUsize>,
    spectrum: F,
) -> Result<()>
where
    F: Fn(usize, bool) -> Result<MultiLayerSpectrum> + Sync,
{
    type SerPlaceholder = fn(usize, bool) -> Result<MultiLayerSpectrum>;
    write_ims_compact_archive_impl::<SerPlaceholder, F>(
        input, output, zstd_level, vendor, synth_chroms, model_a, model_b, chord_source, n_total,
        chunk_width, mobility_grid, mz_summary, frame_sort, Driver::Parallel(spectrum),
    )
}

/// Decode strategy for the shared ims-compact writer: serial (`FnMut`, for the !Sync SDK reader) or
/// parallel (`Fn + Sync`, for the thread-safe native timsrust reader). Both write spectra in strict
/// index order, so the two produce byte-identical archives.
enum Driver<S, P> {
    // `Serial` is only constructed on the Windows/Linux SDK path.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    Serial(S),
    Parallel(P),
}

fn write_ims_compact_archive_impl<S, P>(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    model_a: f64,
    model_b: f64,
    chord_source: &'static str,
    n_total: usize,
    // Chunk width in Th: 50 (`--chunk-size`) or one chunk per frame (`GRID_CHUNK_TH`).
    chunk_width: f64,
    // Whether 1/K0 is stored as TIMS scan numbers under the vendor's ModelType-2 grid (else as
    // plain values — `--no-tims-recalibration`, or a TDF without such a row).
    mobility_grid: bool,
    // Whether the m/z rows carry the vendor model exactly (`bruker_native::mz_model_summary`).
    mz_summary: bruker_native::MzModelSummary,
    // The reader's count of frames whose points its TOF sort re-ordered.
    frame_sort: Option<&std::sync::atomic::AtomicUsize>,
    mut driver: Driver<S, P>,
) -> Result<()>
where
    S: FnMut(usize, bool) -> Result<MultiLayerSpectrum>,
    P: Fn(usize, bool) -> Result<MultiLayerSpectrum> + Sync,
{
    if n_total == 0 {
        bail!("no frames in {}", input.display());
    }
    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let handle = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;

    // Byte-plane intensity: store native counts as Int32 so the writer BYTE_STREAM_SPLITs the column
    // (~ -16% on intensity, lossless; cf. BACKLOG #14). On by default for timsTOF ims-compact; set
    // MZPC_BYTE_PLANE_INTENSITY=0 to opt back out to f32 intensity. Read through `env_flag` so the
    // "off" spellings are the documented ones — a set-but-empty value used to flip the column to
    // Float32 with nothing in the log or the archive saying so.
    let int_intensity = env_flag("MZPC_BYTE_PLANE_INTENSITY").unwrap_or(true);
    // Both facets in the reference implementation's chunk-grid layout (spectra_data stays empty —
    // TDF frames are centroid — but declares the same family): each frame is one or more
    // `MS:1003826` rows whose `mz_grid` / `mean_inverse_reduced_ion_mobility_grid` hold the integer
    // TOF bins and TIMS scan numbers under the frame's own vendor models, attached to the arrays as
    // Params (`bruker_native::ims_grid_arrays`); the policies (tolerance 0) never fit anything. The
    // schema is sampled from the first frame with points, built exactly as the loop builds them.
    let grid = Some(ChunkingStrategy::Grid { chunk_size: chunk_width, grid: None });
    let policies = || -> mzpeak_prototyping::grid::GridPolicyTable {
        use mzpeak_prototyping::grid::GridPolicy;
        std::iter::once(ArrayType::MZArray)
            .chain(mobility_grid.then_some(ArrayType::MeanInverseReducedIonMobilityArray))
            .map(|t| (t.clone(), GridPolicy::new(t, false, Some(mzpeaks::Tolerance::Da(0.0)))))
            .collect()
    };
    let n_frames = max_spectra().map_or(n_total, |m| m.min(n_total));
    let probe = {
        let mut probe = None;
        for i in 0..n_frames.min(64) {
            let spec = match &mut driver {
                Driver::Serial(f) => f(i, int_intensity)?,
                Driver::Parallel(f) => f(i, int_intensity)?,
            };
            let has_points = spec.arrays.as_ref().and_then(|a| a.mzs().ok()).is_some_and(|m| !m.is_empty());
            probe = Some(spec);
            if has_points {
                break;
            }
        }
        probe.ok_or_else(|| anyhow::anyhow!("no frames in {}", input.display()))?
    };
    let mut builder = MzPeakWriterType::<fs::File>::builder()
        .compression(Compression::ZSTD(level))
        .shuffle_mz(true)
        .chunked_encoding(grid.clone())
        .peaks_chunked_encoding(grid.clone())
        .chromatogram_chunked_encoding(None)
        .add_grid_policies(policies())
        .add_peak_grid_policies(policies());
    // The ion-mobility grid is switched on through the writer's override table, as the reference
    // implementation's own converter does (`ArrayConversionHelper`, `--grid-transform-ion-mobility`):
    // the mobility BufferName gets the `GridEncoding` transform, which is what makes the chunk writer
    // encode the array through its policy. Without it the values are stored as a plain f64 list.
    if mobility_grid {
        let overrides = mzpeak_prototyping::writer::ArrayConversionHelper::new(false, false, false, false, false, true)
            .create_type_overrides(grid);
        for (from, to) in overrides.iter() {
            builder = builder
                .add_spectrum_array_override(from.clone(), to.clone())
                .add_spectrum_peak_array_override(from.clone(), to.clone());
        }
    }
    builder = builder
        .sample_array_types_from_spectra(std::iter::once(probe.clone()))
        .sample_array_types_for_peaks_from_spectra(std::iter::once(probe))
        // Per-frame inputs of the vendor's exact TOF→m/z model (`Frames.T1/T2/MzCalibration`) as
        // spectra_metadata columns — the provenance of each row's grid model; the calibration rows
        // themselves go into the `vendor_mz_calibration` index block below. Null on a TDF whose
        // Frames lacks them.
        .add_spectrum_param_field(CustomBuilderFromParameter::from_spec(
            bruker_native::TDF_T1_CURIE,
            "tdf_t1",
            DataType::Float64,
        ))
        .add_spectrum_param_field(CustomBuilderFromParameter::from_spec(
            bruker_native::TDF_T2_CURIE,
            "tdf_t2",
            DataType::Float64,
        ))
        .add_spectrum_param_field(CustomBuilderFromParameter::from_spec(
            bruker_native::TDF_MZ_CAL_ID_CURIE,
            "tdf_mz_calibration_id",
            DataType::Int64,
        ));
    // Peak-facet row-group size (rows) = the per-chunk zstd granularity. Smaller = finer random
    // access (fewer peaks to decompress per frame) but worse compression; default is parquet's 2^20.
    // Tunable via $MZPC_ROW_GROUP_ROWS for benchmarking the size/random-access tradeoff.
    // ponytail: the CHUNKED facet holds ~100× fewer rows (chunks, not points), so parquet's 2^20-row
    // cap yields only ~4 giant row groups → spectrum_index min/max spans thousands of frames → frame
    // random access is ~25× slower. Default it to 8192 chunks/group (measured: 88 groups on Blank,
    // 7.5 vs 13.4 ms/frame — beats the flat layout — at +1% size). $MZPC_ROW_GROUP_ROWS still wins.
    let row_group_rows = std::env::var("MZPC_ROW_GROUP_ROWS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .or(Some(8192));
    if let Some(n) = row_group_rows {
        builder = builder.row_group_size(Some(n));
    }
    let mut writer = builder.try_build(handle, true)?;
    add_processing_metadata(&mut writer);
    // Both ims-compact lanes (native + SDK) attach the MZP:1000006/7 window band to selected ions.
    ensure_mzp_cv(&mut writer);
    // MALDI imaging (timsTOF fleX): each frame's raster position (`imaging::detect`, `bruker_maldi`).
    let maldi = imaging::detect(input, false, &[]).and_then(imaging::Detected::bruker);
    refuse_user_pixel_size_without_grid(input, maldi.is_some())?;
    if let Some(m) = &maldi {
        enable_bruker_imaging(&mut writer, m)?;
    }

    let mut ms1 = Ms1Chroms::default();
    match &mut driver {
        Driver::Serial(spectrum) => {
            for i in 0..n_frames {
                let mut spec = spectrum(i, int_intensity)?;
                if let Some(m) = &maldi {
                    m.attach(&mut spec);
                }
                if synth_chroms {
                    ms1.observe(&spec);
                }
                writer.write_spectrum(&spec)?;
            }
        }
        Driver::Parallel(spectrum) => {
            // #19 + #18: decode frames in parallel (timsrust's mmap-backed `FrameReader::get` is
            // thread-safe random access) AND overlap that decode with the single-threaded
            // encode/compress/write. A dedicated WRITER THREAD owns `writer` + `ms1` and pulls
            // spectra off a bounded channel in the exact order they are sent; the producer decodes a
            // bounded reorder window of frames in parallel (`into_par_iter().collect::<Vec>()`
            // preserves index order) and sends them in strict index order. Single consumer + ordered
            // send => spectra are written in the same order as the serial path => byte-identical
            // output. The bounded channel + window cap memory. Empty frames (NumPeaks=0) decode to an
            // empty spectrum exactly as serial. MZPC_DECODE_WINDOW overrides the window
            // (0/unset => default = 8× the rayon thread count, capped at 128 — past which the
            // bounded channel/window stops helping and just costs memory).
            use rayon::prelude::*;
            let window = std::env::var("MZPC_DECODE_WINDOW")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&w| w > 0)
                .unwrap_or_else(|| (rayon::current_num_threads() * 8).clamp(1, 128));
            // Bounded channel: at most `window` decoded spectra buffered between decode and write, so
            // a slow writer back-pressures the decoder (and vice versa) without unbounded memory.
            let (tx, rx) = std::sync::mpsc::sync_channel::<MultiLayerSpectrum>(window);
            // Perf instrumentation (MZPC_TIMING=1): decode/encode are pipelined (parallel producer +
            // single writer thread), so the wall ≈ max(decode_busy, writer_busy). Comparing the two
            // busy-times against total tells us which stage is the critical path.
            let timing = env_flag("MZPC_TIMING").unwrap_or(false);
            let t_block = std::time::Instant::now();
            let writer_ns = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let decode_ns = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let wns = writer_ns.clone();
            // The writer thread owns writer+ms1 and returns them (or the first write error) on join.
            let maldi_w = maldi.clone();
            let writer_thread = std::thread::spawn(move || -> Result<(MzPeakWriterType<fs::File>, Ms1Chroms)> {
                while let Ok(mut spec) = rx.recv() {
                    if let Some(m) = &maldi_w {
                        m.attach(&mut spec);
                    }
                    if synth_chroms {
                        ms1.observe(&spec);
                    }
                    let s = std::time::Instant::now();
                    writer.write_spectrum(&spec)?;
                    if timing { wns.fetch_add(s.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed); }
                }
                Ok((writer, ms1))
            });
            // Producer: parallel-decode each window, then send in strict index order. On any decode
            // error, drop tx (closes the channel) and surface the error after joining the writer.
            let produce = || -> Result<()> {
                let mut i = 0usize;
                while i < n_frames {
                    let end = (i + window).min(n_frames);
                    let sd = std::time::Instant::now();
                    let batch: Vec<Result<MultiLayerSpectrum>> =
                        (i..end).into_par_iter().map(|j| spectrum(j, int_intensity)).collect();
                    if timing { decode_ns.fetch_add(sd.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed); }
                    for spec in batch {
                        // A send error means the writer thread died (write error) — stop producing;
                        // the real error comes back from the join below.
                        if tx.send(spec?).is_err() {
                            return Ok(());
                        }
                    }
                    i = end;
                }
                Ok(())
            };
            let produce_result = produce();
            drop(tx); // close channel so the writer thread's recv loop ends
            let joined = writer_thread
                .join()
                .map_err(|_| anyhow::anyhow!("ims-compact writer thread panicked"))?;
            // Surface a decode error first (it may be why the writer stopped), then a write error.
            produce_result?;
            let (w, m) = joined?;
            writer = w;
            ms1 = m;
            if timing {
                let total = t_block.elapsed().as_secs_f64();
                let wsec = writer_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9;
                let dsec = decode_ns.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e9;
                let bound = if wsec > dsec { "ENCODE-bound (writer thread)" } else { "DECODE-bound" };
                eprintln!(
                    "[timing] frames={n_frames} total={total:.1}s | decode(parallel busy)={dsec:.1}s  encode+zstd(writer busy)={wsec:.1}s | {bound} | threads={}",
                    rayon::current_num_threads()
                );
            }
        }
    }
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, std::iter::empty(), synth_chroms)?;
    let acquisition_block = fixup_run_metadata(&mut writer, input);

    // Finish: add the ims_calibration index block, embed vendor side-files, finalize, rename. The
    // block describes the grid layout (0.13.0's, now written natively) for readers that want the
    // models spelled out; the models themselves ride on every grid row.
    let mut cal = serde_json::json!({
        "codec": "ims-compact",
        "layout": "grid-transform",
        "tof_encoding": "grid",
        "chunk_bounds": "mz",
        "chunk_width_th": chunk_width,
        "intensity_dtype": if int_intensity { "int32" } else { "float32" },
        "exact": mz_summary.exact,
        "mz_grid": {
            "column": "chunk.mz_grid",
            "model": mzpeak_prototyping::grid::TimsTofMzGrid2::ACCESSION.to_string(),
            "parameters": "[C0, 1e6/sqrt(C1*cf), C2/cf, C3, C4, DigitizerTimebase, DigitizerDelay] of the frame's MzCalibration row, cf = 1 + (dC1*(T1 - Frames.T1) + dC2*(T2 - Frames.T2))/1e6",
            "indices": "[first TOF bin, deltas...] (uint32); t_ns = fma(bin, timebase, delay); solve t_ns = C0 + beta*u + C2*u^2 (+ C3*u^3) for u; m/z = u^2 - C4",
            "evaluation": "mzdata::io::tdf::MzCalibrationModel2::convert_f64 (reference implementation); the chunk bounds are that evaluation at the first and last bin",
            "verified": "1e-9 ppm vs Bruker timsdata SDK on a C2 != 0, C4 != 0 file (tests/fixtures/tdf_diapasef_sdk_golden.json)",
            "fallback": "a frame without a usable MzCalibration row carries the two-point chord below as an MS:1003825 sqrt model",
        },
        "encoding": "byte-stream-split, dictionary off, on the index lists, the intensity and the chunk bounds",
        // The two lanes derive the chord differently: the native lane from GlobalMetadata
        // (MzAcqRangeLower/Upper, DigitizerNumSamples), the SDK lane from the vendor library's
        // own `tims_index_to_mz(frame 1, [0, 1])`. Measured 4.28 ppm apart on 2485.d. It is NOT
        // the archive's calibration (every row carries the vendor model); it is the fallback model
        // of a frame without one, recorded so a reader can tell which chord that would be.
        "chord": {"a": model_a, "b": model_b, "source": chord_source, "mz_from_tof": "(a + b*tof)^2",
                  "note": "timsrust's two-point chord, -5..-11 ppm against the vendor model; only a frame without a usable MzCalibration row is stored on it"},
    });
    // Not every calibration is expressible exactly: a ModelType-2 row's calibrant polynomial has no
    // place in the reference model, and a missing or unknown row leaves the frame on the chord.
    if let Some(note) = &mz_summary.note {
        cal["approximation"] = serde_json::json!(note);
    }
    if let Some(ppm) = mz_summary.max_error_ppm {
        cal["max_error_ppm"] = serde_json::json!(ppm);
    }
    cal["ion_mobility_grid"] = if mobility_grid {
        serde_json::json!({
            "column": "chunk.mean_inverse_reduced_ion_mobility_grid",
            "model": mzpeak_prototyping::grid::TimsTofTimsLinearGrid2::ACCESSION.to_string(),
            "parameters": "[C6, C7, offset, slope] of TimsCalibration ModelType 2: slope = (C3 - C2)/C1, offset = C2 - slope*(C4 + C0)",
            "indices": "TIMS scan number (uint32, 0-based, not delta-coded); 1/K0 = 1/(C6 + C7/(offset + slope*scan))",
            "evaluation": "mzdata::io::tdf::TimsCalibrationModel2::convert (reference implementation); differs from the closed form W/(C7 + C6*W) by at most 1 ulp",
        })
    } else {
        serde_json::json!({"column": null, "note": "1/K0 stored as plain values (no TimsCalibration ModelType-2 row, or --no-tims-recalibration: timsrust's linear approximation, which no grid expresses)"})
    };
    let mut applied = base_transformations(&writer);
    // The grid sorts each frame's points by TOF across mobility scans. Declared from the reader's
    // count of frames that sort changed; the order is recoverable, since mobility is stored per
    // point. The grid encoding itself is exact; it is declared as 0.13.0 declared it.
    if frame_sort.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed) > 0) {
        declare(&mut applied, "sort-by-mz");
    }
    declare(&mut applied, if mobility_grid { "grid-encode:mz,ion_mobility" } else { "grid-encode:mz" });
    if let Some(entry) = mz_summary.transformation {
        declare(&mut applied, entry);
    }
    let (maldi_blocks, maldi_applied) = maldi.as_ref().map(|m| m.index_blocks()).transpose()?.unwrap_or_default();
    for t in maldi_applied {
        declare(&mut applied, t);
    }
    applied.extend(chromatogram_transforms);
    // The vendor's exact calibration, verbatim, so the archive is self-sufficient without the
    // embedded `vendor/analysis.tdf.gz` (`--no-vendor`). Best-effort: a TDF without the table is
    // still a valid ims-compact archive on the two-point model above.
    let tdf = if input.is_dir() { input.join("analysis.tdf") } else { input.to_path_buf() };
    let vendor_calibration = match bruker_native::vendor_mz_calibration(&tdf) {
        Ok(v) => Some(("vendor_mz_calibration".to_string(), v)),
        Err(e) => {
            log::warn!("vendor MzCalibration unavailable ({e}); vendor_mz_calibration index block omitted");
            None
        }
    };
    // Likewise the vendor's scan→1/K0 model (TimsCalibration ModelType 2), which is what the stored
    // `mean_inverse_reduced_ion_mobility` evaluates, so a reader can go back to the scan coordinate.
    let vendor_tims = match bruker_native::vendor_tims_calibration(&tdf) {
        Ok(v) => Some(("vendor_tims_calibration".to_string(), v)),
        Err(e) => {
            log::warn!("vendor TimsCalibration unavailable ({e}); vendor_tims_calibration index block omitted");
            None
        }
    };
    let index_blocks: Vec<(String, serde_json::Value)> = std::iter::once(("ims_calibration".to_string(), cal))
        .chain(acquisition_block)
        .chain(std::iter::once(conversion_route_block(
            "ims-compact",
            if chord_source == "sdk_tims_index_to_mz" { "timsdata" } else { "timsrust" },
            None,
        )))
        .chain(std::iter::once(transformations_block(&applied)))
        .chain(partial_marker(input, max_spectra(), n_frames))
        .chain(vendor_calibration)
        .chain(vendor_tims)
        .chain(maldi_blocks)
        .collect();
    // No aux: `--image`/`--sdrf` are refused on the ims-compact lane (`run`).
    finish_archive(writer, tmp_guard, output, input, vendor, None, &index_blocks)
}

/// Native (timsrust) ims-compact: pure-Rust decoder, default for Bruker TDF.
fn convert_ims_compact_archive(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    tims_recalibration: bool,
    ims_chunked: bool,
    chunk_size_th: f64,
) -> Result<()> {
    let reader = bruker_native::NativeTofReader::open_with(input, tims_recalibration)?;
    let (a, b, n) = (reader.model.a, reader.model.b, reader.len());
    let chunk_width = if ims_chunked { chunk_size_th } else { GRID_CHUNK_TH };
    if !tims_recalibration {
        log::warn!("--no-tims-recalibration: 1/K0 is timsrust's linear approximation, stored as plain values (no TIMS grid)");
    }
    // The native reader is Sync (mmap-backed timsrust FrameReader), so decode frames in parallel.
    let mz_summary = reader.mz_model_summary();
    if let Some(note) = &mz_summary.note {
        log::warn!("{note}");
    }
    write_ims_compact_archive_parallel(input, output, zstd_level, vendor, synth_chroms, a, b, "global_metadata", n, chunk_width, reader.mobility_grid(), mz_summary, Some(reader.frames_reordered()), |i, int| {
        reader.ims_grid_spectrum(i, int)
    })
}

/// Bruker-SDK ims-compact: the same grid layout, but decoded via the official `timsdata` library
/// (handles newer timsTOF, e.g. 5.1.x, that the vendored timsrust can't). Windows/Linux only.
#[cfg(any(windows, target_os = "linux"))]
fn convert_ims_compact_sdk(
    input: &Path,
    output: &Path,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    ims_chunked: bool,
    chunk_size_th: f64,
) -> Result<()> {
    let reader = bruker_sdk::TdfSdkReader::open(input)?;
    let (a, b) = reader.tof_mz_model();
    let n = reader.len();
    let chunk_width = if ims_chunked { chunk_size_th } else { GRID_CHUNK_TH };
    // Diagnostic (MZPC_TDF_SDK_GOLDEN=<out.json>): sample the SDK's own tims_index_to_mz over the
    // run so the ModelType-1 formula can be checked against the vendor library off-box. Never
    // fails the conversion.
    if let Some(out) = std::env::var_os("MZPC_TDF_SDK_GOLDEN").filter(|v| !v.is_empty()) {
        let out = PathBuf::from(out);
        match reader.dump_sdk_golden(&out) {
            Ok(n_pts) => log::info!("MZPC_TDF_SDK_GOLDEN: wrote {n_pts} SDK (frame, tof, m/z) points to {}", out.display()),
            Err(e) => log::warn!("MZPC_TDF_SDK_GOLDEN: no golden dump written to {} ({e:#}); continuing", out.display()),
        }
    }
    // The SDK reader is !Sync: serial decode, the same grid rows as the native lane.
    let mz_summary = reader.mz_model_summary();
    if let Some(note) = &mz_summary.note {
        log::warn!("{note}");
    }
    write_ims_compact_archive(input, output, zstd_level, vendor, synth_chroms, a, b, "sdk_tims_index_to_mz", n, chunk_width, reader.mobility_grid(), mz_summary, Some(reader.frames_reordered()), |i, int| {
        reader.ims_grid_spectrum(i, int)
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn convert_ims_compact_sdk(
    _input: &Path,
    _output: &Path,
    _zstd_level: i32,
    _vendor: Option<&vendor::VendorPolicy>,
    _synth_chroms: bool,
    _ims_chunked: bool,
    _chunk_size_th: f64,
) -> Result<()> {
    Err(UnsupportedVendor(
        "the Bruker timsdata SDK path (--bruker-sdk) is only available on Windows and Linux".into(),
    )
    .into())
}

/// The `transformations` index block — the second half of the fidelity invariant ("preserve as
/// much as possible; every transformation declared in the archive"). Each entry names one
/// declared, bounded change that was APPLIED to this archive's stored data — counted while it was
/// written, never inferred from what the lane was configured to do — so an empty list says the
/// signal is stored as handed over, and a reader (or an audit over a corpus) can tell a masked,
/// re-sorted or grid-quantized archive from a verbatim one without re-deriving it. Entries, each
/// written when its count is above zero: `zero-run-mask` (the writer's zero-run compaction shortened
/// a profile spectrum), `numpress-linear` (an m/z chunk is stored with the lossy codec),
/// `sort-by-mz` (a spectrum was re-ordered, by the lane's reader or by the writer's backstop),
/// `sort-by-time` (the writer's backstop re-ordered a chromatogram by time), `sort-by-wavelength`
/// (the writer's backstop re-ordered a wavelength spectrum by wavelength),
/// `chromatogram-time-to-minutes` (a chromatogram time recorded in seconds or milliseconds was
/// divided into minutes; `chromatogram_time_to_minutes`),
/// `tof-grid:<ppm>ppm` (a statistically fitted integer grid replaced f64 m/z within that bound on a
/// spectrum), `shimadzu:span-trim` (the profile sqrt-grid route left a gridded spectrum's
/// zero-intensity pad at the scan-window bounds out), `agilent:drop-zero-samples` (the profile grid
/// reader left a zero-intensity sample or an all-zero scan out of its sparse point lists),
/// `agilent:intensity-f32-rounding` (a count above 2^24 was rounded into Float32),
/// `agilent:nonfinite-intensity-to-zero` and `agilent:truncate-unequal-arrays` (the MHDAC host stored
/// a NaN/Inf intensity as 0, or cut a spectrum's unequal arrays to one length; `agl::HostCounts`, over
/// the scans the host exported, which `MZPC_MAX_SPECTRA` limits to the ones written),
/// `waters:drop-functions` (a MassLynx function was not written as spectra;
/// `waters::function_transformations`), `waters:sonar-summed` (a written scan was a SONAR
/// function's quadrupole bins summed; counted by `WatersReader::spectrum`),
/// `bruker:trace-unit-rescale` (a written Bruker device trace was recorded in a unit mzdata cannot
/// state and multiplied by the exact factor into one it can — bar into pascal),
/// `bruker:trace-sort-dedup` (a written Bruker device trace was stored out of time order or with
/// repeated samples and was put in time order, each exact (time, value) repeat kept once),
/// `thermo:target-only-isolation-window` (a Thermo precursor window the reader library computed
/// without a stated width was written target-only), `thermo:invalid-precursor-reference-dropped` (a
/// Thermo precursor reference named the spectrum itself or one of no lower MS level and was
/// cleared), and the native SciEX glue's counted value
/// changes `sciex:nan-intensity-to-zero`, `sciex:clamp-intensity-to-f32` and
/// `sciex:truncate-unequal-arrays` (`sciex_run::GlueValueChanges`), and
/// `mzml:dangling-reference-dropped` (an mzML or imzML reference that names no entry of the source's
/// lists was dropped; [`mzml_refs`]). An entry names the transformation and never how often it was
/// applied, which the run's warning says; `tof-grid:<ppm>ppm` is the one entry with a parameter, the
/// bound its grid was accepted within. [`finish_archive`] mirrors the list into this conversion's
/// processing method ([`mirror_transformations`]) and writes the `fidelity` block beside it, which
/// says by how much ([`fidelity`]). An entry that changes spectrum signal also belongs in
/// [`fidelity::SIGNAL_TRANSFORMATIONS`], the set `--lossless` fails on.
fn transformations_block(applied: &[String]) -> (String, serde_json::Value) {
    ("transformations".to_string(), serde_json::json!(applied))
}

/// The entries the writer itself applied, from its own counters rather than its configuration:
/// `zero-run-mask` when the mask shortened a profile spectrum, `numpress-linear` when a numpress
/// chunk was stored, `sort-by-mz` when the writer's backstop re-sorted a spectrum the lane handed
/// over out of m/z order (all three `spectrum_signal_tally`), and `sort-by-time` /
/// `sort-by-wavelength` when the same backstop re-sorted a chromatogram by time or a wavelength
/// spectrum by wavelength (`chromatogram_signal_tally`, `wavelength_signal_tally`). Read after the
/// chromatograms are written and before `finish_parquet`.
fn base_transformations(writer: &MzPeakWriterType<fs::File>) -> Vec<String> {
    let tally = writer.spectrum_signal_tally();
    let mut applied = Vec::new();
    if tally.zero_runs_masked > 0 {
        applied.push("zero-run-mask".to_string());
    }
    if tally.numpress_chunks > 0 {
        applied.push("numpress-linear".to_string());
    }
    if tally.resorted > 0 {
        applied.push("sort-by-mz".to_string());
    }
    if writer.chromatogram_signal_tally().resorted > 0 {
        applied.push("sort-by-time".to_string());
    }
    if writer.wavelength_signal_tally().resorted > 0 {
        applied.push("sort-by-wavelength".to_string());
    }
    applied
}

/// The Thermo guard's entries: `thermo:target-only-isolation-window` when it rewrote any window,
/// `thermo:invalid-precursor-reference-dropped` when it cleared any precursor reference. How many
/// of each is in the guard's warnings ([`thermo_isolation::UnstatedWidthGuard::report`]).
fn thermo_window_transformation(guard: Option<&thermo_isolation::UnstatedWidthGuard>) -> Vec<String> {
    let Some(g) = guard else { return Vec::new() };
    [(g.rewritten() > 0, "thermo:target-only-isolation-window"), (g.invalid_parents() > 0, thermo_isolation::INVALID_PARENT)]
        .into_iter()
        .filter_map(|(applied, entry)| applied.then(|| entry.to_string()))
        .collect()
}

/// Add one entry to a `transformations` list, once: `sort-by-mz` can come both from the lane's own
/// re-sort and from the writer's backstop.
fn declare(applied: &mut Vec<String>, entry: impl Into<String>) {
    let entry = entry.into();
    if !applied.contains(&entry) {
        applied.push(entry);
    }
}

/// What `--image` and `--sdrf` gave the lane, for the lanes that accept them.
///
/// `None` in [`finish_archive`] means "this lane embeds no aux", which is NOT the same as an empty
/// `Some`: [`embed_aux::embed_into_archive`] also auto-discovers an `<input-stem>-opticalimage.*`
/// sibling, so an empty `Some` on the ims-compact, `--agilent-grid`, native-vendor or native-SCIEX
/// lanes — all of which REFUSE both flags (`run`) — would start embedding files they never embedded.
struct AuxInputs<'a> {
    images: &'a [PathBuf],
    sdrf: Option<&'a Path>,
}

/// **The one archive epilogue.** Every lane that writes an `.mzpeak` ends here: flush Parquet, read
/// the two signal facets back for the `fidelity` block (and, under `--lossless`, fail unless they
/// are bit-exact), write the lane's index blocks IN ORDER, stream-embed vendor side-files + vendor
/// metadata, then a FlexImaging sequence's registered image (every lane; `embed_sequence_image`),
/// then optical images (`--image` + sibling discovery) and an SDRF (`--sdrf`) — adding
/// the `metadata.imaging` / `metadata.study` / `metadata.sample_metadata` blocks — close the ZIP,
/// and only then rename the temporary onto `output`.
///
/// Through 0.11.5 there were six copies of this sequence (M17), and they had drifted: one lane dropped
/// the `acquisition_time` block, another applied a different vendor-embed rule, and `--sdrf` on
/// `--tof-grid` silently embedded nothing until 0.9.13. The lane-specific part is now exactly the
/// three arguments that differ — the ordered `index_blocks`, whether a vendor policy applies, and
/// whether the lane takes aux — so a new lane cannot forget a step, only choose one.
///
/// `index_blocks` is written in the given order, so a lane that wants its calibration block first
/// puts it first. The rename is last: a failure anywhere above leaves `output` untouched and the
/// `TmpGuard` removes the partial file.
fn finish_archive(
    mut writer: MzPeakWriterType<fs::File>,
    tmp_guard: TmpGuard,
    output: &Path,
    input: &Path,
    vendor: Option<&vendor::VendorPolicy>,
    aux: Option<AuxInputs<'_>>,
    index_blocks: &[(String, serde_json::Value)],
) -> Result<()> {
    // The lane's block, its intensity counts resolved against the type each facet's intensity
    // column has in the writer's schema: a spectrum whose array is of another type was cast into it.
    let schemas = writer.spectrum_facet_schemas();
    let lane_fidelity = index_blocks
        .iter()
        .find(|(key, _)| key == fidelity::BLOCK)
        .map(|(_, block)| fidelity::resolve_intensities(block, [schemas[0].as_deref(), schemas[1].as_deref()]));
    let lane_fidelity = lane_fidelity.as_ref();
    // Three entries are declared here, for every lane, from the evidence the `fidelity` block is
    // then written from, so `transformations` cannot stay silent where that block reports a
    // change: `delta-ulp` (the writer's count of delta chunks that are not exact by construction,
    // per facet, against the lane's source types), `intensity-f32-rounding` and
    // `intensity-type-narrowing` (the lane's counts of source intensities the stored column does
    // not hold: stored as the nearest float32, or cast into a column of another type).
    let mut declared: Vec<String> = index_blocks
        .iter()
        .find(|(key, _)| key == "transformations")
        .and_then(|(_, block)| block.as_array())
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect();
    let at_risk = writer.spectrum_signal_tally_by_facet().map(|t| t.delta_chunks_at_risk);
    if fidelity::delta_ulp_declared(lane_fidelity, at_risk) {
        log::info!(
            "{} delta-encoded m/z chunks span more than a factor of two: a decoded 64-bit m/z can be one unit in the \
             last place off its source (declared as {}; --lossless stores every value exactly)",
            at_risk.iter().sum::<u64>(),
            fidelity::DELTA_ULP
        );
        declare(&mut declared, fidelity::DELTA_ULP);
    }
    let (rounded, narrowed) = fidelity::intensities_changed(lane_fidelity);
    if rounded > 0 {
        log::warn!(
            "{rounded} intensities are stored as the nearest float32 of a source value no float32 holds \
             (declared as {}; --lossless stores the source's type)",
            fidelity::INTENSITY_F32_ROUNDING
        );
        declare(&mut declared, fidelity::INTENSITY_F32_ROUNDING);
    }
    if narrowed > 0 {
        log::warn!(
            "{narrowed} intensities are stored in a column whose type does not hold their source value: the input's \
             intensity arrays change type, and a facet has one intensity column (declared as {}; --lossless stores \
             a type that holds every value, or fails)",
            fidelity::INTENSITY_TYPE_NARROWING
        );
        declare(&mut declared, fidelity::INTENSITY_TYPE_NARROWING);
    }
    // The (amended) `transformations` block, mirrored into the conversion's processing method
    // before the metadata is written: here, so no lane can declare one without the other. A lane
    // that handed over no block gets one only when there is something to say.
    let has_block = index_blocks.iter().any(|(key, _)| key == "transformations");
    let amended = transformations_block(&declared);
    let index_blocks: Vec<&(String, serde_json::Value)> = index_blocks
        .iter()
        .map(|block| if block.0 == "transformations" { &amended } else { block })
        .chain((!has_block && !declared.is_empty()).then_some(&amended))
        .collect();
    let applied: Vec<&str> = declared.iter().map(String::as_str).collect();
    if has_block || !applied.is_empty() {
        mirror_transformations(&mut writer, &applied);
    }
    extend_archive_processing_pipelines(&mut writer);
    // The bound a ModelType-2 timsTOF lane states for the calibrant polynomial it leaves out.
    let calibrant_ppm = index_blocks.iter().find(|(key, _)| key == "ims_calibration").and_then(|(_, cal)| cal["max_error_ppm"].as_f64());
    let mut zip: ZipArchiveWriter<fs::File> = writer.finish_parquet()?;
    zip.flush().context("flushing the archive before its signal facets are read back")?;
    // The fidelity block: the lane's count of what the reader handed over (when the lane counts),
    // completed from the two signal facets as they now sit in the archive. A record, so a failure
    // to read them back costs the block and a warning, not the conversion; under `--lossless` it
    // is the evidence, and its absence fails the run.
    let started = std::time::Instant::now();
    let fidelity_block = match fidelity::complete(lane_fidelity, tmp_guard.path(), &applied, calibrant_ppm) {
        Ok(block) => {
            log::debug!("fidelity block: signal facets read back in {:.3} s", started.elapsed().as_secs_f64());
            Some(block)
        }
        Err(e) if lossless() => return Err(e.context("--lossless: reading the written signal back")),
        Err(e) => {
            log::warn!("fidelity index block not written: {e:#}");
            None
        }
    };
    if let (true, Some(block)) = (lossless(), &fidelity_block) {
        fidelity::check_lossless(block, &applied)?;
    }
    // Which signal facets hold whole spectra (chromatograms) per row group, checked on the facets
    // as written: the promise a reader needs to decode row groups in parallel.
    let row_groups_block = fidelity::row_group_alignment(tmp_guard.path()).unwrap_or_else(|e| {
        log::warn!("row_groups index block not written: {e:#}");
        None
    });
    // A lane's additions to `file_description` (the contacts, `--keep-contact`): merged into the
    // block the writer copied to the index at close — its own model has no slot for them, so the
    // block is completed here rather than in vendored code — key by key, nothing of the writer's
    // replaced.
    if let Some((_, extra)) = index_blocks.iter().find(|(key, _)| key == FILE_DESCRIPTION_BLOCK) {
        let mut description = zip.index().metadata.get(FILE_DESCRIPTION_BLOCK).cloned().unwrap_or_else(|| serde_json::json!({}));
        if let (Some(description), Some(extra)) = (description.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                description.insert(key.clone(), value.clone());
            }
        }
        zip.add_index_metadata(FILE_DESCRIPTION_BLOCK, &description).context("writing the file_description index block")?;
    }
    for (key, block) in index_blocks.iter().filter(|(key, _)| key != fidelity::BLOCK && key != FILE_DESCRIPTION_BLOCK) {
        zip.add_index_metadata(key, block)
            .with_context(|| format!("writing {key} index block"))?;
    }
    if let Some(block) = &fidelity_block {
        zip.add_index_metadata(fidelity::BLOCK, block).context("writing fidelity index block")?;
    }
    if let Some(block) = &row_groups_block {
        zip.add_index_metadata(fidelity::ROW_GROUPS_BLOCK, block).context("writing row_groups index block")?;
    }
    embed_vendor_members(&mut zip, input, vendor)?;
    // The FlexImaging sequence's image with its teach-point registration, on every lane that read
    // a `.mis` (the `bruker_maldi` block says), before any `--image`: it is `images/image_0000`.
    embed_aux::embed_sequence_image(&mut zip, input).context("embedding the FlexImaging sequence's image")?;
    if let Some(aux) = aux {
        embed_aux::embed_into_archive(&mut zip, input, aux.images, aux.sdrf)
            .context("embedding optical images / SDRF")?;
    }
    zip.finish().map_err(|e| anyhow::anyhow!("finalizing archive: {e}"))?;
    tmp_guard.finish(output)?;
    Ok(())
}

/// The one vendor side-file rule, used by every lane that writes an archive. A vendor DIRECTORY
/// input (a Bruker `.d` of any kind, an Agilent `.d`, a Waters `.raw`) has its side-files embedded
/// under `vendor/` as the lane's policy says: preserve by default except the raw signal files of BAF,
/// Agilent MassHunter and Waters directories ([`vendor::VendorPolicy::builtin`]), the bulk-binary drop
/// the lossless ims-compact policy adds, and every `--aux` rule on top. A Thermo `.raw` gets its trailer and
/// status-log facets. Through 0.11.5 only TDF/TSF directories qualified here while `--agilent-grid`
/// and ims-compact embedded any directory themselves, so a BAF `.d`, an Agilent `.d` on the MHDAC
/// lane and a Waters `.raw` embedded nothing and `--aux` did nothing on them, silently. A
/// single-file input has no side-files; `run` names `--aux` inert there.
fn embed_vendor_members(
    zip: &mut ZipArchiveWriter<fs::File>,
    input: &Path,
    vendor: Option<&vendor::VendorPolicy>,
) -> Result<()> {
    if let Some(policy) = vendor {
        if input.is_dir() {
            vendor::embed_into_archive(zip, input, policy).context("embedding vendor files")?;
        } else if is_thermo_raw(input) {
            embed_thermo_trailers(zip, input)?;
        }
    }
    Ok(())
}

/// The warning for `--aux` on an input it cannot act on: side-files are embedded from a vendor
/// directory only ([`embed_vendor_members`]), so on a single file the rules change nothing.
fn aux_inert_note(input: &Path, given: &[&'static str]) -> Option<String> {
    (given.contains(&"--aux") && !input.is_dir()).then(|| {
        format!(
            "--aux is inert for {}: only a vendor directory input (a .d or .raw directory) has side-files to embed",
            input.display()
        )
    })
}

fn is_thermo_raw(input: &Path) -> bool {
    input.is_file()
        && input.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("raw"))
}

/// True when mzdata would read `input` through Thermo's RawFileReader, decided as its `open_path`
/// decides: the extension, looked up through a `.gz` suffix (`x.raw.gz`), else a Thermo header in
/// the first 500 bytes, gunzipped when they are gzip. Nothing past those bytes is read; a file that
/// cannot be read is not Thermo here and fails in its own open.
fn mzdata_reads_thermo_raw(input: &Path) -> bool {
    use mzdata::io::{MassSpectrometryFormat, infer_format};
    input.is_file() && infer_format(input).is_ok_and(|(format, _)| format == MassSpectrometryFormat::ThermoRaw)
}

/// Embed a Parquet facet built in memory, its CV prefixes noted for the archive's `cv_list`
/// (Draft 6 audit #3: every prefix used anywhere, proprietary facets included).
fn embed_parquet_facet(zip: &mut ZipArchiveWriter<fs::File>, bytes: Vec<u8>, fe: mzpeak_prototyping::archive::FileEntry) -> Result<()> {
    let bytes = bytes::Bytes::from(bytes);
    let mut usage = mzpeak_prototyping::cv_scope::CvUsage::default();
    usage.parquet(bytes.clone(), &fe.name, &Default::default())?;
    zip.add_file_from_read(&mut &bytes[..], None::<&String>, Some(fe))?;
    zip.note_cv_usage(usage);
    Ok(())
}

/// Build + embed the Thermo `vendor_scan_trailers.parquet` proprietary facet (Track 2). Best-effort:
/// a trailer-read failure is logged but does not abort the (already-written) conversion.
fn embed_thermo_trailers(zip: &mut ZipArchiveWriter<fs::File>, input: &Path) -> Result<()> {
    // #21: open the Thermo RawFileReader ONCE and share it across all three metadata facets, instead
    // of re-opening (re-spinning the .NET RawFileReader) three times. A failure to open is fatal for
    // every facet, so report it once and skip them all (matching the prior per-facet warn behavior).
    let handle = match thermorawfilereader::RawFileReader::open(input) {
        Ok(h) => h,
        Err(e) => {
            log::warn!("skipping Thermo vendor metadata facets (open failed): {e}");
            return Ok(());
        }
    };
    match thermo_trailers::build_trailer_facet(&handle) {
        Ok(Some(bytes)) => {
            let fe = mzpeak_prototyping::archive::FileEntry::new(
                "vendor_scan_trailers.parquet".to_string(),
                mzpeak_prototyping::archive::EntityType::Spectrum,
                mzpeak_prototyping::archive::DataKind::Proprietary,
            );
            embed_parquet_facet(zip, bytes, fe).context("embedding vendor_scan_trailers.parquet")?;
            log::info!("embedded Thermo vendor_scan_trailers facet");
        }
        Ok(None) => log::debug!("no Thermo scan trailers to embed"),
        Err(e) => log::warn!("skipping Thermo trailer facet: {e:#}"),
    }
    let proprietary = |name: &str| {
        mzpeak_prototyping::archive::FileEntry::new(
            name.to_string(),
            mzpeak_prototyping::archive::EntityType::Spectrum,
            mzpeak_prototyping::archive::DataKind::Proprietary,
        )
    };
    match thermo_status::build_status_log_facet(&handle) {
        Ok(Some(bytes)) => {
            embed_parquet_facet(zip, bytes, proprietary("vendor_status_log.parquet")).context("embedding vendor_status_log.parquet")?;
            log::info!("embedded Thermo vendor_status_log facet");
        }
        Ok(None) => log::debug!("no Thermo status logs to embed"),
        Err(e) => log::warn!("skipping Thermo status-log facet: {e:#}"),
    }
    match thermo_status::build_trailer_wide_facet(&handle) {
        Ok(Some(bytes)) => {
            embed_parquet_facet(zip, bytes, proprietary("vendor_scan_trailers_wide.parquet")).context("embedding vendor_scan_trailers_wide.parquet")?;
            log::info!("embedded Thermo vendor_scan_trailers_wide facet");
        }
        Ok(None) => log::debug!("no Thermo wide trailers to embed"),
        Err(e) => log::warn!("skipping Thermo wide-trailer facet: {e:#}"),
    }
    Ok(())
}

/// Convert a Bruker BAF `.d` (Q-TOF) → mzPeak via the vendor SDK (feature `bruker_sdk`,
/// Windows/Linux only). Mirrors `convert_tsf`. UNTESTED on macOS (no SDK) — verified to compile.
#[cfg(any(windows, target_os = "linux"))]
fn convert_baf(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    let reader = bruker_baf::BafReader::open_with(input, None, representation())?;
    // What the baf2sql cache's `Properties` table states (instrument series, serial, software, time).
    // The digested members come from the directory itself, through `fixup_run_metadata`.
    let hints = VendorHints { run_metadata: Some(reader.run_metadata()), ..Default::default() };
    convert_vendor_reader(input, output, chunk, zstd_level, vendor, synth_chroms, hints, reader.len(), |i| reader.spectrum(i))
}

/// Convert a Bruker TDF/TSF `.d` → mzPeak via the official Bruker **timsdata** SDK (opt-in
/// `--bruker-sdk`), a parallel path to the default pure-Rust readers. Windows/Linux only — there is
/// no macOS timsdata build, so the non-(win|linux) stub returns the typed unsupported error (exit 3).
/// Hooks into the same `MultiLayerSpectrum` seam every native reader uses.
#[cfg(any(windows, target_os = "linux"))]
fn convert_bruker_sdk(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    let reader = bruker_sdk::BrukerSdkReader::open(input)?;
    // A TDF frame arrives mobility-major and the reader re-sorts it by m/z; declared from its count.
    let hints = VendorHints { counters: reader.reorder_counter().map(|c| ("sort-by-mz", c)).into_iter().collect(), ..Default::default() };
    convert_vendor_reader(input, output, chunk, zstd_level, vendor, synth_chroms, hints, reader.len(), |i| reader.spectrum(i))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn convert_bruker_sdk(
    _input: &Path,
    _output: &Path,
    _chunk: Option<ChunkingStrategy>,
    _zstd_level: i32,
    _vendor: Option<&vendor::VendorPolicy>,
    _synth_chroms: bool,
) -> Result<()> {
    Err(UnsupportedVendor(
        "the Bruker timsdata SDK path (--bruker-sdk) is only available on Windows and Linux".into(),
    )
    .into())
}

/// Convert a Shimadzu `.lcd` → mzPeak via the Shimadzu.LabSolutions.IO .NET glue (Windows-only,
/// UNTESTED here). Mirrors `convert_sciex`, but centroid/profile arrays feed the standard writer
/// seam (no TOF-grid inversion). Needs `$MZPC_SHIMADZU_GLUE` + `$MZPC_PWIZ_DIR` at runtime.
#[cfg(windows)]
fn convert_shimadzu(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    representation: RepresentationArg,
) -> Result<()> {
    let rep = match representation {
        RepresentationArg::Both => shimadzu::Representation::Both,
        RepresentationArg::Profile => shimadzu::Representation::Profile,
        RepresentationArg::Centroid => shimadzu::Representation::Centroid,
    };
    // Digest FIRST: once the vendor DLL has the file open it holds a byte-range lock and the read
    // fails with os error 33 (seen on the 2.8 GB DIA runs; the small files happened to slip through).
    let source_sha1 = match embed_aux::sha1_hex(input) {
        Ok(hex) => Some(hex),
        Err(e) => {
            log::warn!("could not digest {}: {e}", input.display());
            None
        }
    };
    // Size + mtime, taken at the same moment as the digest and for the same reason: the vendor
    // library has no read-only open, so it holds this file read-write for the whole conversion, and
    // one of its code paths was already caught committing changes back into the `.lcd`. Compared
    // again once the handle is closed — see the check after `convert_vendor_reader` below.
    let source_before = embed_aux::SourceFingerprint::of(input);
    let reader = shimadzu::ShimadzuReader::open_with(input, rep)?;
    // (`MZPC_SHIMADZU_PROBE=N` — the "what does the reader hand back" diagnostic — is handled in
    // `run` before any lane is entered, see `shimadzu_probe_lever`: this lane only runs with `-o`,
    // so a probe here always swallowed the requested archive.)
    let info = reader.instrument_info();
    // `SampleInfo.AnalysisDate` is a naive local time: it goes to the `acquisition_time` index block,
    // never to `run.start_time` (see `run_metadata`). Every other run fact this lane knows is the
    // instrument, set below the old way (the lane predates the seam).
    // The `.lcd` itself states the run start as a UTC FILETIME plus the writer's GMT offset, the
    // sample and the LabSolutions version (`shimadzu_meta`); the DLL's `AnalysisDate` (empty in this
    // host, see BACKLOG) is only the fallback.
    let run_meta = shimadzu_meta::read(input).or_else(|| info.analysis_date.as_deref().and_then(|d| {
        // The DLL renders `dd.MM.yyyy HH:mm:ss`-style or ISO text depending on locale; accept both.
        let text = d.trim();
        let parsed = run_metadata::parse_vendor_time(text, "Shimadzu SampleInfo.AnalysisDate")
            .ok()
            .or_else(|| {
                ["%d.%m.%Y %H:%M:%S", "%d/%m/%Y %H:%M:%S", "%m/%d/%Y %H:%M:%S", "%d.%m.%Y %H:%M"]
                    .iter()
                    .find_map(|f| chrono::NaiveDateTime::parse_from_str(text, f).ok())
                    .map(|n| run_metadata::AcquisitionTime::Naive { wall_clock: n, source: "Shimadzu SampleInfo.AnalysisDate" })
            });
        if parsed.is_none() {
            log::warn!("Shimadzu SampleInfo.AnalysisDate {text:?} not understood; not recorded");
        }
        parsed.map(|t| run_metadata::VendorRunMetadata { start_time: Some(t), ..Default::default() })
    }));
    // The MS unit's model and serial come from the file's system configuration (`shimadzu_meta`);
    // the model names the instrument, the vendor library's `SystemName()` is the operator's name for
    // the whole system.
    let stated_model = run_meta
        .as_ref()
        .and_then(|m| m.instrument.as_ref())
        .and_then(|ic| ic.params.iter().find(|p| p.curie() == Some(curie!(MS:1000031))))
        .map(|p| p.value.to_string());
    let mut hints = VendorHints {
        instrument: shimadzu_instrument(&info, stated_model.as_deref()),
        source_sha1,
        run_metadata: run_meta,
        // The terms ProteoWizard's Reader_Shimadzu states on the source file; ids here are `scan=N`.
        source_file_params: vec![
            run_metadata::term(1003009, "Shimadzu Biotech LCD format"),
            run_metadata::term(1002898, "Shimadzu Biotech QTOF nativeID format"),
        ],
        ..Default::default()
    };
    // The vendor's own chromatograms — one TIC/base-peak pair per acquisition event, as LabSolutions
    // exports them. A failure here is said out loud rather than silently costing them.
    hints.chromatograms = match reader.chromatograms() {
        Ok(c) => {
            log::info!("Shimadzu: {} chromatogram(s) from the vendor library", c.len());
            c
        }
        Err(e) => {
            log::warn!("the vendor's chromatograms could not be read and are NOT stored: {e}");
            Vec::new()
        }
    };
    // Profile facet as an exact sqrt grid (see `shimadzu_grid`): probe dense profile spectra across
    // the run for the run-wide step; if the fit holds, every spectrum that fits is stored on the
    // chunk grid with its own `MS:1003825` model (`shimadzu_grid_route`), and any that does not
    // keeps f64 m/z as a raw chunk row. Within vendor rounding, NOT bit-exact: the axis is the
    // vendor's own sqrt lattice and the fit is accepted only when it reproduces every m/z to within
    // `shimadzu_grid::TOL` (1e-9 Da: the vendor's ±5e-10 rounding plus f64 slack).
    //
    // Neither grid (this one or the centroid lattice below) under `--layout point` (`chunk` is
    // `None`): both are chunk layouts, and either one beside the point layout on the other facet
    // mixed two layout families in one entity (review 2026-09-30 §E). The point layout stores the
    // f64 m/z the vendor library returns.
    let grid_step = if chunk.is_some() { shimadzu_grid_step(&reader) } else { None };
    if let Some(step) = grid_step {
        hints.data_grid = Some(exact_sqrt_grid_policy());
        log::info!(
            "Shimadzu profile axis is an exact sqrt grid (run-wide c1 = {step:.15}); storing each \
             spectrum on the chunk grid with its MS:1003825 model"
        );
    }
    // Centroid facet: the vendor's `MassHigh` is an Int64 at 1e-9 Da (and the coarse `Mass` under
    // MZPC_SHIMADZU_COARSE_MZ=1 lies on the same lattice), so the peaks facet takes the reference
    // implementation's fitted linear grid (`lattice_fit_grid_policy`; the same treatment the mzML
    // lane gives the LabSolutions export of these files). `--no-mz-lattice` (config `no_mz_lattice`,
    // `$MZPC_NO_MZ_LATTICE`) keeps f64 m/z here too, so the flag means the same thing on every lane.
    let lattice = chunk.is_some() && representation_may_centroid() && mz_lattice_enabled();
    if lattice {
        hints.peak_grid = Some(lattice_fit_grid_policy());
    }
    hints.transformations.extend(shimadzu_mz_transformations(lattice, shimadzu_grid::coarse_mz_requested()));
    // The per-facet totals ("N spectra on the sqrt grid") are counted by
    // `convert_vendor_reader` over the written spectra and logged there (`FacetTally::report`);
    // this closure only reports each spectrum's route.
    let result = convert_vendor_reader(
        input, output, chunk, zstd_level, vendor, synth_chroms, hints,
        reader.len(),
        |i| {
            let spec = reader.spectrum(i)?;
            let (spec, profile_grid, profile_span_trimmed) = match grid_step {
                Some(step) => shimadzu_grid_route(spec, step),
                None => (spec, None, false),
            };
            Ok(VendorSpectrum { spectrum: spec, routes: FacetRoutes { profile_grid, profile_span_trimmed } })
        },
    );
    // Dropping the reader calls the glue's `Close`, which releases the vendor's handle on the
    // `.lcd`. Only after that can the file be stat'ed for what the library left behind.
    drop(reader);
    if let Some(what) =
        embed_aux::describe_source_rewrite(source_before.as_ref(), embed_aux::SourceFingerprint::of(input).as_ref())
    {
        log::warn!(
            "the Shimadzu library MODIFIED the input while reading it ({what}): {}. The vendor API \
             has no read-only open, so the file is held read-write for the whole conversion; a \
             commit back to its OLE2 storage is a known hazard of that. The MS:1000569 SHA-1 in \
             this archive describes the file as it was BEFORE the conversion and no longer matches \
             the file on disk. Verify the input against your own copy.",
            input.display()
        );
    }
    result
}

/// Run-wide sqrt-grid step from dense profile spectra spread across the run, or `None` when this
/// file's profile axis is not an exact grid (coarse `Mass` data, or no profile at all).
#[cfg(windows)]
fn shimadzu_grid_step(reader: &shimadzu::ShimadzuReader) -> Option<f64> {
    let stores_profile = reader.stores_profile();
    log::info!("Shimadzu grid probe: stores_profile = {stores_profile:?}");
    if !stores_profile.unwrap_or(false) {
        return None;
    }
    // Probe up to 64 spectra spread over the run. Blind_P1_pos_012's profile spectra are small
    // (median 76 points, only 324/13,200 reach 200), so the density floor is 64 points — enough for
    // an unambiguous bin assignment — and HEK's (median 3,491) clear it trivially.
    let n = reader.len();
    let stride = (n / 64).max(1);
    let mut dense: Vec<Vec<f64>> = Vec::new();
    let mut i = 0;
    while i < n && dense.len() < 64 {
        if let Ok(spec) = reader.spectrum(i) {
            if spec.signal_continuity() == mzdata::spectrum::SignalContinuity::Profile {
                if let Some(arrays) = spec.arrays.as_ref() {
                    if let (Ok(mz), Ok(inten)) = (arrays.mzs(), arrays.intensities()) {
                        let (a, b) = shimadzu_grid::signal_span(&inten);
                        if b - a >= 64 {
                            dense.push(mz[a..b].to_vec());
                        }
                    }
                }
            }
        }
        i += stride;
    }
    let step = shimadzu_grid::run_wide_step(&dense);
    log::info!(
        "Shimadzu grid probe: {} probes with >= 64 profile points (of {} sampled), run-wide step = {step:?}",
        dense.len(),
        (n + stride - 1) / stride
    );
    let step = step?;
    // The grid must actually hold on the probes (coarse Mass data has ~5e-5 residuals and fails).
    let fits = dense.iter().filter(|mz| shimadzu_grid::fit_spectrum(mz, step).is_some()).count();
    log::info!("Shimadzu grid probe: {fits}/{} probes fit within {:e}", dense.len(), shimadzu_grid::TOL);
    if fits * 10 < dense.len() * 9 {
        log::info!(
            "Shimadzu profile axis: sqrt grid fits only {fits}/{} probes; keeping f64 m/z",
            dense.len()
        );
        return None;
    }
    Some(step)
}

/// Put a fitting profile spectrum on the exact sqrt grid — the grid values with the per-spectrum
/// `MS:1003825` model attached (`sqrt_grid_arrays`), which the writer stores as a chunk-grid row;
/// leave anything else (centroid-only spectra, off-grid spectra) untouched. The second value is
/// the [`FacetRoutes::profile_grid`] outcome: `None` for a spectrum with no profile to route. The
/// third is [`FacetRoutes::profile_span_trimmed`]: whether a gridded spectrum had a zero pad to trim.
/// Host-independent (only the `.lcd` reader is Windows-only) so the routing is testable anywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn shimadzu_grid_route(
    spec: MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>,
    step: f64,
) -> (MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>, Option<bool>, bool) {
    if spec.signal_continuity() != mzdata::spectrum::SignalContinuity::Profile {
        return (spec, None, false);
    }
    let Some(arrays) = spec.arrays.as_ref() else { return (spec, None, false) };
    let (Ok(mz), Ok(inten)) = (arrays.mzs(), arrays.intensities()) else { return (spec, None, false) };
    // Unequal source arrays are not this route's to reconcile: `&mz[a..b]` with a span measured on
    // the intensities would PANIC when m/z is the shorter one, and quietly gridding the overlap
    // would drop the tail. Decline the route and let the untouched spectrum take the f64 lane,
    // where the writer's own alignment handling applies. (`require_aligned_arrays` is the hard
    // error used where the caller can still refuse the whole conversion; here there is a correct
    // fallback, so take it.)
    if mz.len() != inten.len() {
        log::warn!(
            "Shimadzu profile grid declined for spectrum {}: {} m/z values vs {} intensities",
            spec.description().index,
            mz.len(),
            inten.len()
        );
        return (spec, Some(false), false);
    }
    // Fit and store the signal span only: the zero-intensity pad points at the scan-window bounds
    // are off-grid by construction, so a fit over the untrimmed array would reject every spectrum.
    // Trimming here is also what keeps them out of the archive — the writer would keep one of them
    // (its zero-run compaction preserves a boundary zero per run); see `shimadzu_grid::signal_span`.
    let (a, b) = shimadzu_grid::signal_span(&inten);
    let trimmed = a > 0 || b < inten.len();
    let (mz, inten) = (&mz[a..b], &inten[a..b]);
    let Some((grid, k)) = shimadzu_grid::fit_spectrum(mz, step) else {
        return (spec, Some(false), false);
    };
    let Ok((out, recon)) = sqrt_grid_arrays(grid.c0, grid.c1, &k, inten) else {
        return (spec, Some(false), false);
    };
    let mut descr = spec.description().clone();
    // The summary terms, stated explicitly (the same rule on every grid lane).
    //
    // WHICH POINTS: the SIGNAL SPAN of the PROFILE trace (`mz`/`inten` above are already the
    // `signal_span` slice) — the points this route writes to the `spectra_data` facet.
    //
    //  * Span, not the untrimmed source array: the zero-intensity pad at the scan-window bounds is
    //    off-grid and dropped. It carries no intensity, so the TIC is identical either way, but the
    //    observed-m/z range must describe the stored points, not the padded scan window.
    //  * PROFILE, not the centroid list that a dual `.lcd` scan carries alongside it. A dual scan
    //    writes both facets, and the two sum differently (Blind_P1_pos_012 spectrum 0: profile
    //    13,220, centroid 12,877). The profile sum is the one that keeps this lane self-consistent:
    //    it is exactly what the writer derives for the SAME file with `--tof-grid` off (the raw
    //    array map wins over the peak list in `raw_summaries`), and it matches the writer's own
    //    precedence for `base_peak_mz` on every dual archive. The published `HEK_PosOAD1.mzpeak`
    //    settles it from within: its 9 never-broken rows (off-lattice spectra kept as f64) carry
    //    the PROFILE sum exactly — row 149 is 672,849 profile vs 607,167 centroid, and the column
    //    says 672,849 — so the other 2,092 must state the same thing. Note the TIC/BPC
    //    CHROMATOGRAMS now read these very terms (`chromatogram_summary`), so they state the
    //    profile sum too and the two can no longer disagree.
    //  * the RECONSTRUCTED coordinates `grid.mz(k)`, not the source f64. This lane's fit is exact
    //    to `shimadzu_grid::TOL` (1e-9 Da) so the two agree to well past f32 display precision, but
    //    the contract is "the summary describes the stored points" and it is stated the same way on
    //    every grid lane rather than depending on how tight one lane's tolerance happens to be.
    // A `debug_assert_eq!` here was a no-op in the shipped release build, and the failure it was
    // guarding is not benign: `set_gridded_spectrum_summary` refuses a misaligned pair, which would
    // leave this spectrum with NO MS:1000285/504/505 — the exact zero-summary defect this route
    // exists to prevent — inside an archive that still exits 0. The length guard above makes this
    // unreachable (`fit_spectrum` returns one `k` per m/z); if it ever is reached, decline the route.
    if recon.len() != inten.len() {
        log::warn!(
            "Shimadzu profile grid declined for spectrum {}: fit returned {} bins for {} intensities",
            spec.description().index,
            recon.len(),
            inten.len()
        );
        return (spec, Some(false), false);
    }
    set_gridded_spectrum_summary(&mut descr, &recon, inten);
    let out = MultiLayerSpectrum::new(descr, Some(out), spec.peaks.clone(), spec.deconvoluted_peaks.clone());
    (out, Some(true), trimmed)
}

/// The PSI-MS term for the Shimadzu model a `.lcd` states: the descendant of MS:1000124 "Shimadzu
/// instrument model" in the vocabulary mzdata embeds whose name the stated model is, or begins with
/// before a non-alphanumeric — `LCMS-9030 wo PDA` is an LCMS-9030 (MS:1002998); the longest such name
/// wins, so an `LCMS-8030 Plus` is not an LCMS-8030. A model the vocabulary does not know keeps the
/// family term, the stated name as its value. Until 0.16.0 every `.lcd` was written MS:1002998 (the
/// LCMS-9030) under the family's name, whatever its model (review 2026-09-30 §E). Host-independent
/// (only the `.lcd` reader is Windows-only) so it is testable anywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn shimadzu_model_term(model: &str) -> Param {
    use mzdata::params::MSVocabulary;
    // What `main` does first; a unit test has no `main`.
    MSVocabulary::init_static();
    let stated = model.trim().to_lowercase();
    let names_it = |name: &str| {
        stated.strip_prefix(name.to_lowercase().as_str()).is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
    };
    MSVocabulary::children_of_recursive(curie!(MS:1000124))
        .into_iter()
        .filter_map(|c| MSVocabulary::get(c.0))
        .filter(|t| names_it(&t.name))
        .max_by_key(|t| t.name.len())
        .map(|t| Param::builder().name(t.name.as_ref()).curie(t.curie()).build())
        .unwrap_or_else(|| run_metadata::term_str(1000124, "Shimadzu instrument model", model))
}

/// The m/z transformations the native Shimadzu lane declares: the fitted centroid grid when the
/// lattice is armed, and the coarse 1e-4 `Mass` field (a 100× coarser value than `MassHigh`)
/// whenever the glue read it. `Glue.cs` (`DecideMassScale`) reads `Mass` on the env var alone, for
/// profile and centroids, under any layout and lattice setting, so the declaration depends on
/// nothing else; it once sat inside the lattice guard and went missing under `--layout point`,
/// `--no-mz-lattice` and `--representation profile` (review 2026-09-30 §E). Host-independent so it
/// is testable anywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn shimadzu_mz_transformations(lattice: bool, coarse_mz: bool) -> Vec<String> {
    let mut declared = Vec::new();
    if lattice {
        declared.push(GRID_FIT_TRANSFORMATION.to_string());
    }
    if coarse_mz {
        declared.push("shimadzu:coarse-mz".to_string());
    }
    declared
}

/// Instrument configuration from what the vendor API states — and only that. `SystemName()` is the
/// model; `DeviceID = MSID_QTFL` names the Q-TOF family, so the quadrupole + TOF analysers are not
/// in doubt; the ion source is asserted only when the spectra say `ESI`. No detector is invented.
#[cfg(windows)]
/// The instrument configuration of a `.lcd`: the model's PSI-MS term (`shimadzu_model_term`), the model — the MS
/// unit's name from the file's system configuration (`LCMS-9030`) when `stated_model` has it, else the
/// vendor library's `SystemName()`, which is the operator's name for the whole system (`neo-ms`) and is
/// then kept as a user param — and the components ProteoWizard's Reader_Shimadzu states for the QTFL
/// family: an ESI source when the library says so, two quadrupoles and the TOF, and a microchannel-plate
/// detector counting pulses. The vendor API states only the device family (`DeviceID`) and the
/// ionization; the serial number comes in through `run_metadata` (merged, never overriding).
fn shimadzu_instrument(info: &shimadzu::ShimadzuInstrumentInfo, stated_model: Option<&str>) -> Option<InstrumentConfiguration> {
    let system_name = info.system_name.clone();
    let model = stated_model.map(str::to_string).or_else(|| system_name.clone())?;
    let mut cfg = InstrumentConfiguration { id: 0, ..Default::default() };
    cfg.params.push(shimadzu_model_term(&model));
    cfg.params.push(Param::builder().name("instrument model").curie(curie!(MS:1000031)).value(model.clone()).build());
    if let Some(name) = system_name.filter(|n| *n != model) {
        cfg.params.push(Param::new_key_value("system name", name));
    }
    let mut order = 1;
    if info.ionization.as_deref() == Some("ESI") {
        cfg.components.push(Component {
            component_type: ComponentType::IonSource,
            order,
            params: vec![Param::builder().name("electrospray ionization").curie(curie!(MS:1000073)).build()],
        });
        order += 1;
    }
    if info.device_id.as_deref().is_some_and(|d| d.contains("QTFL")) {
        for (name, curie) in [("quadrupole", curie!(MS:1000081)), ("quadrupole", curie!(MS:1000081)), ("time-of-flight", curie!(MS:1000084))] {
            cfg.components.push(Component {
                component_type: ComponentType::Analyzer,
                order,
                params: vec![Param::builder().name(name).curie(curie).build()],
            });
            order += 1;
        }
        cfg.components.push(Component {
            component_type: ComponentType::Detector,
            order,
            params: vec![
                Param::builder().name("microchannel plate detector").curie(curie!(MS:1000114)).build(),
                Param::builder().name("pulse counting").curie(curie!(MS:1000118)).build(),
            ],
        });
    }
    Some(cfg)
}

/// Emit `{"index","n","mz":[..4],"intensity":[..8]}` per spectrum, for comparison against the
/// vendor mzML export. Deliberately prints raw heads: the rotation shows up as the first values
/// being alien while the rest are the oracle's values shifted.
#[cfg(windows)]
fn shimadzu_probe(reader: &shimadzu::ShimadzuReader, n: usize) -> Result<()> {
    use mzdata::prelude::SpectrumLike;
    for i in 0..n.min(reader.len()) {
        let spec = reader.spectrum(i)?;
        // BOTH facets: on a dual file the raw arrays hold the profile and the centroid list rides
        // as the peak set, so printing only the raw arrays hides the very list under investigation.
        let (n_data, mz_head, in_head) = match spec.raw_arrays() {
            Some(arrays) => {
                let mz = arrays.mzs()?;
                let inten = arrays.intensities()?;
                (
                    mz.len(),
                    mz.iter().take(4).map(|v| format!("{v:.6}")).collect::<Vec<_>>().join(","),
                    inten.iter().take(8).map(|v| format!("{v}")).collect::<Vec<_>>().join(","),
                )
            }
            None => (0, String::new(), String::new()),
        };
        let (n_peaks, pk_mz, pk_in) = match spec.peaks.as_ref() {
            Some(peaks) => (
                peaks.len(),
                peaks.iter().take(4).map(|p| format!("{:.6}", p.mz)).collect::<Vec<_>>().join(","),
                peaks.iter().take(8).map(|p| format!("{}", p.intensity)).collect::<Vec<_>>().join(","),
            ),
            None => (0, String::new(), String::new()),
        };
        println!(
            "{{\"index\":{i},\"id\":\"{}\",\"n_data\":{n_data},\"mz\":[{mz_head}],\"intensity\":[{in_head}],\
             \"n_peaks\":{n_peaks},\"peak_mz\":[{pk_mz}],\"peak_intensity\":[{pk_in}]}}",
            spec.id(),
        );
    }
    Ok(())
}

/// Convert a SciEX `.wiff`/`.wiff2` → mzPeak via the Clearcore2 .NET glue (`src/sciex.rs`, compiled
/// on Windows only; there is no cargo feature). Mirrors `convert_tsf`. Needs `$MZPC_SCIEX_GLUE` (or
/// the release layout's `glue\sciex`) and `$MZPC_PWIZ_DIR` at runtime (see glue/sciex/README.md).
#[cfg(windows)]
fn convert_sciex(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    tof_grid: Option<TofGridMode>,
) -> Result<()> {
    // Native `.wiff` is read through Clearcore2, which currently exposes only decoded f64 m/z — not
    // the flight-time index or the mass-calibration coefficients. Strategy (B) (always grid, lossless,
    // straight from the vendor calibration — like the Agilent `MSProfile.bin` reader) therefore needs
    // a glue extension to surface SCIEX's calibration. Until then the lane INVERTS the decoded f64
    // per-spectrum into the TOF grid (`sqrt(m/z)=c0+c1·k`), storing `tof_index` + per-spectrum
    // {c0,c1}. Per-spectrum coefficients absorb per-scan c0 drift (which defeats a run-wide grid —
    // the ZenoTOF case). Off-lattice spectra (sparse/MS2) stay f64. `chunk` is unused (the grid uses
    // the point facet, not chunked m/z).
    //
    // That inversion is a bounded-lossy TRANSFORM (within `tof_grid::ppm_tol()`), and until 0.9.13
    // it was unconditional — `--tof-grid` never reached this lane, so there was no way to keep the
    // exact f64 the vendor library returned. The fidelity invariant ("preserve as much as possible;
    // every transformation declared") needs the opt-out, so the resolved mode is threaded through:
    // not given → `auto` (the previous behaviour, so existing archives and recipes are unchanged);
    // `off` → exact f64 for every spectrum; `on` → the run-wide clock fit is required.
    let mode = tof_grid.unwrap_or(TofGridMode::Auto);
    convert_sciex_grid(input, output, chunk, zstd_level, vendor, synth_chroms, mode)
}

/// Native SCIEX `.wiff` → mzPeak with a PER-SPECTRUM TOF grid (the Agilent grid lane's per-spectrum
/// `tof_c0`/`tof_c1` columns + the shared `tof_index` axis). For each spectrum we fit
/// `sqrt(m/z)=c0+c1·k` from the Clearcore2 f64 m/z and store the integer `tof_index`; a reader
/// recovers `m/z=(tof_c0+tof_c1·tof_index)²` per spectrum. Off-lattice spectra keep exact f64 m/z.
/// Each spectrum is filed by the representation Clearcore2 reports (profile → `spectra_data`,
/// centroid → `spectra_peaks`); both facets declare the axis and an f64 `mz` (M6).
#[cfg(windows)]
fn convert_sciex_grid(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    // Deliberately unused: `vendor::embed_into_archive` WALKS A DIRECTORY (`collect_files(dot_d…)`),
    // and a SCIEX input is a `.wiff` FILE. There are no side-files under it to embed, so the policy
    // has nothing to act on here — unlike the Bruker `.d` and Agilent `.d` lanes, which do call it.
    // Kept in the signature so every convert_* lane takes the same arguments.
    _vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    // `Off`: no spectrum is gridded — every one keeps the exact f64 m/z the vendor library returned
    // and no `tof_calibration` block is written (there is no transform to declare). `On`: the
    // run-wide clock fit must succeed. `Auto`: the behaviour before the mode existed.
    mode: TofGridMode,
) -> Result<()> {
    // The source members are digested BEFORE Clearcore2 opens them (the `.wiff` and, when present,
    // its `.wiff.scan` sibling — ProteoWizard lists both).
    let wiff_name = input.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let scan_name = format!("{wiff_name}.scan");
    let member_names = [wiff_name.as_str(), scan_name.as_str()];
    let (source_files, default_source) = run_metadata::source_files_from_members(
        input.parent().unwrap_or(Path::new(".")),
        &run_metadata::MemberPolicy {
            members: run_metadata::Members::Explicit(&member_names),
            file_format: Some(run_metadata::term(1000562, "ABI WIFF format")),
            id_format: Some(run_metadata::term(1000770, "WIFF nativeID format")),
            default_member: Some(wiff_name.as_str()),
        },
    );
    let sample = sciex_sample();
    let reader = sciex::SciexReader::open_run(input, sample)?;
    let total = reader.len();
    if total == 0 {
        bail!("no spectra in {}", input.display());
    }
    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let handle = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;

    // Probe spectra spread across the run: feed the f64 data-facet schema (chunk-aware) AND fit the
    // run-wide digitizer clock c1. The SCIEX clock is GLOBAL (only c0 drifts per scan), so a single c1
    // lets even sparse SWATH/DIA MS2 windows grid against the shared lattice (per-spectrum c1
    // estimation fails on them).
    let probe_step = (total / 16).max(1);
    let mut probes: Vec<MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>> = Vec::new();
    let mut pi = 0usize;
    while pi < total && probes.len() < 16 {
        if let Ok(s) = reader.spectrum(pi) {
            probes.push(s);
        }
        pi += probe_step;
    }
    let samples: Vec<Vec<f64>> = probes
        .iter()
        .filter_map(|s| s.arrays.as_ref().and_then(|a| a.mzs().ok()).map(|c| c.into_owned()))
        .filter(|v| v.len() >= 64)
        .collect();
    let c1_global = if mode == TofGridMode::Off { None } else { tof_grid::fit(&samples).map(|f| f.grid.c1) };
    if mode == TofGridMode::On && c1_global.is_none() {
        bail!(
            "--tof-grid on: {} has no run-wide integer TOF lattice reconstructing within {:.2} ppm \
             (no digitizer clock fit); use --tof-grid auto for the per-spectrum fallback, or \
             --tof-grid off for exact f64 m/z",
            input.display(),
            tof_grid::ppm_tol()
        );
    }
    if mode == TofGridMode::Off {
        log::info!("--tof-grid off: storing the exact f64 m/z Clearcore2 returned for every spectrum");
    }
    // The probe reads above went through the glue too: count only what the loop below writes.
    reader.take_value_changes();

    // Both facets in the reference implementation's chunk-grid layout whenever the grid is in play:
    // a gridded spectrum is an `MS:1003825` row (its per-spectrum model on the m/z array,
    // `sciex_grid_spectrum`), an off-lattice one a raw `MS:1000576` row with its exact f64 m/z.
    // Profile spectra file to `spectra_data`, centroid ones to `spectra_peaks` (M6). Measured on the
    // 0.10.2 corpus rebuild: 9.2 % of the points on MSV000093587 Sample002 are off the lattice,
    // 3.2 % on PXD011326, 2.7 % on PXD053710 — those rows are raw f64 either way. Under
    // `--tof-grid off` nothing is gridded and both facets keep the requested chunking.
    let grid_chunk = || Some(ChunkingStrategy::Grid { chunk_size: GRID_CHUNK_TH, grid: None });
    let (data_chunk, peaks_chunk) = if mode == TofGridMode::Off { (chunk.clone(), chunk) } else { (grid_chunk(), grid_chunk()) };
    let mut builder = MzPeakWriterType::<fs::File>::builder()
        .buffer_size(buffer_spectra())
        .compression(Compression::ZSTD(level))
        .shuffle_mz(true)
        .chunked_encoding(data_chunk)
        .peaks_chunked_encoding(peaks_chunk)
        // ponytail: chromatograms are POINT layout, never chunked. Passing the spectrum strategy
        // here produced a `chunk` struct with no chunk_start/chunk_end columns, so the chunk builder
        // saw an empty main axis, wrote 0 time and 0 intensity points, and spilled the whole
        // intensity array into an uncompressed `auxiliary_arrays` blob in chromatograms_metadata —
        // losing the time axis outright. 99 of 330 reference archives are affected. A chromatogram
        // is a few thousand points; chunking bought nothing.
        .chromatogram_chunked_encoding(None)
        .sample_array_types_from_spectra(probes.clone().into_iter())
        .sample_array_types_for_peaks_from_spectra(probes.into_iter());
    if mode != TofGridMode::Off {
        builder = builder.add_grid_policies(exact_sqrt_grid_policy()).add_peak_grid_policies(exact_sqrt_grid_policy());
    }
    let mut writer = builder.try_build(handle, !keep_zero_runs())?;
    add_processing_metadata(&mut writer);

    let mut ms1 = Ms1Chroms::default();
    let len = max_spectra().map_or(total, |m| m.min(total));
    let (mut n_grid, mut n_f64) = (0usize, 0usize);
    let mut max_ppm = 0.0f64;
    for i in 0..len {
        let spec = reader.spectrum(i)?;
        let mz: Vec<f64> = spec
            .arrays
            .as_ref()
            .and_then(|a| a.mzs().ok())
            .map(|c| c.into_owned())
            .unwrap_or_default();
        // Prefer the global-c1 fit (grids sparse MS2 windows too); fall back to a per-spectrum fit.
        // Under `off` there is no fit at all: exact f64 for every spectrum.
        let fit = if mode == TofGridMode::Off {
            None
        } else {
            c1_global
                .and_then(|c1| tof_grid::fit_one_c1(&mz, c1))
                .or_else(|| tof_grid::fit_one(&mz))
        };
        let out = match fit {
            Some((grid, tof_index, ppm)) => {
                max_ppm = max_ppm.max(ppm);
                n_grid += 1;
                sciex_grid_spectrum(&spec, &tof_index, grid)?
            }
            None => {
                // Off-lattice: exact f64 m/z, representation untouched (M6).
                n_f64 += 1;
                spec
            }
        };
        if synth_chroms {
            ms1.observe(&out);
        }
        writer.write_spectrum(&out)?;
    }
    log::info!(
        "SCIEX per-spectrum grid: wrote {len} spectra ({n_grid} gridded tof_index, {n_f64} kept f64); \
         max round-trip {max_ppm:.4} ppm"
    );
    let value_changes = reader.take_value_changes();
    if let Some(msg) = value_changes.warning() {
        log::warn!("{msg}; declared in `transformations`");
    }
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, std::iter::empty(), synth_chroms)?;
    // What the WIFF states about the run (instrument, serial, Analyst version, acquisition time,
    // the sample's name) plus the digested members; a naive acquisition time becomes an index block.
    let acquisition_block = reader.run_metadata(sample).and_then(|mut m| {
        m.source_files = source_files;
        m.default_source_file = default_source;
        run_metadata::apply(&mut writer, m)
    });
    let fixup_block = fixup_run_metadata(&mut writer, input);
    let acquisition_block = acquisition_block.or(fixup_block);
    let mut applied = base_transformations(&writer);

    applied.extend(chromatogram_transforms);
    // The per-spectrum fit is accepted within a ppm bound (`max_ppm` is this run's worst case; it
    // has run at ~5 ppm on the published MSV000095995 archive), and the archive says so. No
    // `tof_calibration` block since the chunk-grid layout: the model rides on every grid row.
    // The lane does not count its source (Clearcore2's arrays are the glue's choice), so its
    // fidelity block holds only what the fits measured: `max_ppm`, the worst accepted fit.
    let mut lane_fidelity = None;
    if n_grid > 0 {
        let entry = format!("tof-grid:{}ppm", tof_grid::ppm_tol());
        let observed = fidelity::ObservedMzError { max_abs: None, max_rel_ppm: max_ppm };
        lane_fidelity = Some(fidelity::with_observed((fidelity::BLOCK.to_string(), serde_json::json!({})), &entry, observed));
        applied.push(entry);
    }
    applied.extend(value_changes.transformations());
    let index_blocks: Vec<(String, serde_json::Value)> = acquisition_block
        .into_iter()
        .chain(std::iter::once(transformations_block(&applied)))
        .chain(partial_marker(input, max_spectra(), len))
        .chain(lane_fidelity)
        .collect();
    // A `.wiff` is a FILE: `vendor::embed_into_archive` walks a vendor DIRECTORY, so this lane has
    // no side-files to embed and passes no policy (hence the `_vendor` parameter). No aux either —
    // `--image`/`--sdrf` are refused on the native lanes (`run`).
    finish_archive(writer, tmp_guard, output, input, None, None, &index_blocks)
}

/// Build a gridded SCIEX spectrum: the grid values with the per-spectrum `MS:1003825` model attached
/// (`sqrt_grid_arrays`) + intensity (f32). Keeps the source description (RT, MS level, polarity — and
/// the representation Clearcore2 stated, which decides the facet; M6).
#[cfg(windows)]
fn sciex_grid_spectrum(
    spec: &MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>,
    tof_index: &[i32],
    grid: tof_grid::TofGrid,
) -> Result<MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>> {
    // Both arrays are decoded up front and a failure is propagated, not swallowed: an empty
    // intensity vector would silently write an empty spectrum, and an empty m/z vector would make
    // the summary helper state `total_ion_current = 0` over points that do exist.
    let arrays = spec.arrays.as_ref().context("SCIEX grid spectrum has no arrays")?;
    let intensity: Vec<f32> = arrays
        .intensities()
        .map_err(|e| anyhow::anyhow!("decoding SCIEX intensity: {e}"))?
        .into_owned();
    let src_mzs: Vec<f64> = arrays
        .mzs()
        .map_err(|e| anyhow::anyhow!("decoding SCIEX m/z: {e}"))?
        .into_owned();

    let mut descr = spec.description().clone();
    // Summarize from the RECONSTRUCTED m/z — the grid values the archive stores — not the source
    // f64 being replaced. Every point of this spectrum is on the lattice (that is why it took this
    // route), so the two are the same SET of points, but "on the lattice" means "within
    // `tof_grid::ppm_tol()`", not "identical": on the published MSV000095995 archive the source and
    // reconstructed base-peak m/z differ by 4.6 ppm. The vendor shim clamps a length disagreement
    // to `Math.Min` before we ever see it (counted, and declared as `sciex:truncate-unequal-arrays`),
    // so an unequal pair here is a decode failure that must stop the conversion, not something to
    // summarize half of.
    require_aligned_arrays(
        "SCIEX grid",
        spec.description().index,
        src_mzs.len(),
        intensity.len(),
    )?;
    require_aligned_arrays(
        "SCIEX grid (tof_index)",
        spec.description().index,
        tof_index.len(),
        intensity.len(),
    )?;
    let (out, recon) = sqrt_grid_arrays(grid.c0, grid.c1, tof_index, &intensity)?;
    set_gridded_spectrum_summary(&mut descr, &recon, &intensity);
    Ok(MultiLayerSpectrum::new(descr, Some(out), None, None))
}

/// Convert a Waters MassLynx `.raw` → mzPeak (Windows-runtime-only, UNTESTED here).
///
/// Unlike SciEX/Shimadzu this lane has NO .NET glue in the loop: [`waters::WatersReader`] loads
/// `MassLynxRaw.dll` directly with `libloading` and calls its C exports. So it needs
/// `$MZPC_MASSLYNX_DIR` (or `$MZPC_PWIZ_DIR`) at runtime and nothing else.
#[cfg(windows)]
fn convert_waters(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    // Native `.raw` is read through MassLynx, which exposes decoded f64 m/z (not the raw flight-time
    // index or the mass-calibration coefficients). The statistical TOF-grid detector (strategy A) is
    // deliberately NOT used here — it is gated to the mzML path — so `.raw` stores exact f64 m/z.
    let reader = waters::WatersReader::open(input)?;
    let mut hints = VendorHints { run_metadata: waters_meta::read(input), ..Default::default() };
    // What each function is and what became of it, on every run with or without drift bins, and
    // the functions the archive leaves out or sums.
    hints.index_blocks.push(("waters_functions".to_string(), reader.functions_block()));
    hints.transformations.extend(reader.transformations());
    // A SONAR function's scans are read as its quadrupole bins summed: the reader counts those
    // scans, and `waters:sonar-summed` is declared from that count over the written spectra.
    hints.counters.push((waters::SONAR_SUMMED, reader.sonar_counter()));
    // Ion-mobility functions arrive as frames whose bins interleave and are re-sorted by m/z
    // (`waters.rs`): the reader counts the frames that sort moved, and `sort-by-mz` is declared from
    // that count over the written spectra. Readers get the run's drift table + CCS calibration.
    hints.counters.push(("sort-by-mz", reader.reorder_counter()));
    // Each data-facet column under the encoding a sample of the run compressed best under
    // (`encoding_prescan`); `MZPC_ENCODING_PRESCAN=0` keeps the writer's fixed encodings.
    hints.encoding_prescan = env_flag("MZPC_ENCODING_PRESCAN").unwrap_or(true);
    // Imaging (MALDI / DESI): the reader attaches each scan's pixel, fitted to its laser positions —
    // the Waters branch of imaging detection, which needs MassLynx open.
    if let Some(im) = reader.imaging() {
        waters_imaging_hints(im, &mut hints)?;
    }
    if let Some(block) = reader.drift_block() {
        hints.index_blocks.push(("waters_drift".to_string(), block));
        // Frames interleave 200 traces: the zero-run mask would strip bin boundaries across bins,
        // and the drift column must be declared even if the IMS function is a small part of the run.
        hints.keep_zero_runs = true;
        hints.probe_indices = reader.probe_indices();
        // The drift column is declared through the per-function probes above; an explicit
        // `data_facet_fields` push of the f32 array (as the TDF lane does for `tof`) declares the
        // POINT-layout shape and made the chunked writer panic on a column-type mismatch
        // (box round 21) — the chunked secondary-array field shape needs its own constructor first.
    }
    convert_vendor_reader(input, output, chunk, zstd_level, vendor, synth_chroms, hints, reader.len(), |i| reader.spectrum(i))
}

/// A Waters imaging run's hints: with a grid, the grid, the `metadata.imaging` marker and the
/// `waters_imaging` block; laser positions that fit no grid get the block alone, saying why — no
/// positions, no marker (review 2026-09-30 B14). Outside `convert_waters` so every host compiles it.
#[cfg_attr(not(windows), allow(dead_code))]
fn waters_imaging_hints(im: &waters::WatersImaging, hints: &mut VendorHints) -> Result<()> {
    let Some(mut grid) = im.scan_settings() else {
        hints.index_blocks.push(("waters_imaging".to_string(), im.block()));
        return Ok(());
    };
    // `--pixel-size`, the lanes' one rule: a single row's lone x step gets its y, steps that agree
    // are left alone, a differing size is refused unless --force.
    let user_row = match imaging::user_pixel_size() {
        Some(u) => imaging::apply_user_pixel_size(&mut grid, &u, "the grid fitted to the MassLynx laser positions")?,
        None => None,
    };
    let marker = im.marker(&grid, user_row.as_ref());
    let mut blocks = vec![("imaging".to_string(), marker), ("waters_imaging".to_string(), im.block())];
    let mut transformations = im.transformations();
    if let Some(row) = user_row {
        blocks.push(("imaging_pixel_size".to_string(), serde_json::json!([row])));
        transformations.push(imaging::USER_SUPPLIED);
    }
    hints.imaging = Some(ImagingHints { grid, blocks, transformations });
    Ok(())
}

/// Convert a native Agilent MassHunter `.d` → mzPeak through the net48 MHDAC host (`agilent.rs`;
/// Windows only; IM-QTOF runs are refused before this point). Mirrors `convert_tsf`.
#[cfg(windows)]
fn convert_agilent(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    let reader = agilent::AgilentReader::open(input)?;
    // NaN/Inf intensities stored as 0 and arrays cut to one length, as the host counted them.
    let hints = VendorHints { instrument: reader.instrument(), transformations: reader.transformations(), ..Default::default() };
    convert_vendor_reader(input, output, chunk, zstd_level, vendor, synth_chroms, hints, reader.len(), |i| reader.spectrum(i))
}

/// Shared writer wiring for a custom (non-mzdata) reader: probe-derived schema + write loop + empty chromatogram + run-metadata defaults + vendor-embed + atomic rename. Used by
/// every custom-reader path (Bruker TSF/BAF, SciEX, Agilent) so they don't each duplicate the body.
/// What a vendor reader can state about the run beyond its spectra — asserted only when present.
#[derive(Default)]
struct VendorHints {
    /// Instrument identity for `instrument_configuration_list`; applied only if the writer's list
    /// is still empty after the generic fixup (i.e. the run/scans reference configuration 0 with
    /// nothing behind it).
    instrument: Option<InstrumentConfiguration>,
    /// `spectra_data` on the reference implementation's chunk grid, one chunk per spectrum, under
    /// this grid policy (the Shimadzu profile sqrt grid: each spectrum carries its exact
    /// `MS:1003825` model, `exact_sqrt_grid_policy`). `None`: the requested chunking.
    data_grid: Option<mzpeak_prototyping::grid::GridPolicyTable>,
    /// `spectra_peaks` on the chunk grid (50-Th chunks) under this policy (the Shimadzu centroid
    /// lists: `lattice_fit_grid_policy`). `None`: the requested chunking.
    peak_grid: Option<mzpeak_prototyping::grid::GridPolicyTable>,
    /// Index blocks (`waters_functions` …) added to `mzpeak_index.json` at finish.
    index_blocks: Vec<(String, serde_json::Value)>,
    /// MS:1000569 SHA-1 of the input, computed BEFORE the vendor reader opened it. The Shimadzu DLL
    /// holds a byte-range lock on the `.lcd` for as long as it is open, so hashing afterwards fails
    /// on large files (`os error 33`) — msconvert hashes first for the same reason. When present,
    /// the `sourceFile` entry is seeded with it so `fixup_run_metadata` neither re-hashes nor warns.
    source_sha1: Option<String>,
    /// Lane-specific entries for the `transformations` index block (see [`transformations_block`]);
    /// the writer-level ones (zero-run mask, numpress) are added by `convert_vendor_reader`.
    transformations: Vec<String>,
    /// What the vendor file states about the run (sample, time, instrument, software, members):
    /// merged field by field before `fixup_run_metadata` — see `run_metadata`.
    run_metadata: Option<run_metadata::VendorRunMetadata>,
    /// The chromatograms the vendor library hands over (the Shimadzu per-event TIC and base-peak
    /// traces), stored as they are; `finish_chromatograms` sums a TIC or base-peak chromatogram only
    /// for the kind missing here.
    chromatograms: Vec<Chromatogram>,
    /// Terms for the `sourceFile` entry beside its SHA-1: the file-format and nativeID-format terms
    /// ProteoWizard states for this reader.
    source_file_params: Vec<Param>,
    /// Keep zero-intensity runs (the writer's zero-run mask OFF). Set by lanes whose spectra
    /// interleave several traces in one array — Waters drift frames: masked across bins, the
    /// mask deleted 3–6 % of the per-bin trace boundaries (review 2026-09-09).
    keep_zero_runs: bool,
    /// Spectrum indices the writer samples for its data-facet schema instead of the default
    /// six-probe stride, so a column only some functions carry (the drift array of a mixed
    /// IMS/non-IMS Waters run) is declared regardless of where those spectra sit.
    probe_indices: Vec<usize>,
    /// A reader's own counts, each with the `transformations` entry it declares: the entry is
    /// written when its counter grew while the spectra were WRITTEN (the schema probes go through the
    /// same reader first and do not count). `sort-by-mz` for the spectra a reader re-sorted into m/z
    /// order itself (the `--bruker-sdk` TDF reader: the SDK hands over mobility-major frames; the
    /// native Waters reader: a frame's drift bins interleave); `waters:sonar-summed` for the scans the
    /// Waters reader read as a SONAR function's quadrupole bins summed.
    counters: Vec<(&'static str, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
    /// Run the encoding pre-scan ([`encoding_prescan`]) before writing: each data-facet column is
    /// written under the encoding a sample of the run compressed best under. The Waters lane sets
    /// it; `MZPC_ENCODING_PRESCAN=0` turns it off.
    encoding_prescan: bool,
    /// The lane stores m/z exactly (the Bruker TSF lane, owner decision D9): numpress-linear is
    /// never written; the default rule weighs delta against the point layout on the sample and
    /// keeps the smaller EXACT arm, and without the trial (`MZPC_ENCODING_PRESCAN=0`) the point
    /// layout is written (`choose_mz_encoding`), so the archive is exact on every path.
    exact_mz: bool,
    /// An imaging run whose reader attaches each spectrum's pixel itself (Waters laser positions).
    imaging: Option<ImagingHints>,
}

/// A vendor reader whose spectra carry their pixel (`IMS:1000050/51`): the grid for
/// `scan_settings_list`, the index blocks (the `metadata.imaging` marker among them) and the
/// `transformations` entries. The writer gets the position columns and the IMS vocabulary.
struct ImagingHints {
    grid: mzdata::meta::ScanSettings,
    blocks: Vec<(String, serde_json::Value)>,
    transformations: Vec<&'static str>,
}

/// One spectrum from a vendor reader, with its routing outcome for the run summary. Every reader
/// that routes nothing returns a bare `MultiLayerSpectrum` and converts through `From`.
struct VendorSpectrum {
    spectrum: MultiLayerSpectrum,
    /// Which axis encoding the profile facet of this spectrum took, for the run summary.
    routes: FacetRoutes,
}

impl From<MultiLayerSpectrum> for VendorSpectrum {
    fn from(spectrum: MultiLayerSpectrum) -> Self {
        Self { spectrum, routes: FacetRoutes::default() }
    }
}

/// Per-spectrum routing outcome of a vendor lane that puts the profile axis on an exact grid
/// (today only the Shimadzu lane's sqrt grid). `None` = the spectrum had no profile to route (or
/// the lane has no grid); `Some(true)` = on the grid; `Some(false)` = the fit failed and the
/// spectrum kept f64 m/z.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FacetRoutes {
    profile_grid: Option<bool>,
    /// The profile sqrt-grid route left this gridded spectrum's zero-intensity pad at the
    /// scan-window bounds out (`shimadzu:span-trim`).
    profile_span_trimmed: bool,
}

/// Run totals of [`FacetRoutes`], counted over the WRITTEN spectra only. The counting used to sit
/// in the Shimadzu routing closure, which `convert_vendor_reader` also calls for its ≤ 6 schema
/// probes before the write loop — so the logged totals exceeded the spectrum count by the probe
/// count (13,206 for a 13,200-spectrum file).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FacetTally {
    /// Profile facet: on the sqrt grid / kept f64 m/z.
    profile_grid: usize,
    profile_f64: usize,
    /// Gridded profile spectra whose zero pad the route left out: `shimadzu:span-trim`.
    profile_span_trimmed: usize,
}

impl FacetTally {
    fn record(&mut self, routes: FacetRoutes) {
        self.profile_span_trimmed += usize::from(routes.profile_span_trimmed);
        match routes.profile_grid {
            Some(true) => self.profile_grid += 1,
            Some(false) => self.profile_f64 += 1,
            None => {}
        }
    }

    /// The summary line the Shimadzu lane used to log itself; silent for a lane that routes
    /// nothing (every other vendor reader).
    fn report(&self) {
        if self.profile_grid + self.profile_f64 > 0 {
            log::info!(
                "Shimadzu profile facet: {} spectra on the sqrt grid, {} kept f64 m/z",
                self.profile_grid, self.profile_f64
            );
        }
    }
}

fn convert_vendor_reader<S: Into<VendorSpectrum>>(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    hints: VendorHints,
    len: usize,
    spectrum: impl FnMut(usize) -> Result<S>,
) -> Result<()> {
    let tally = convert_vendor_reader_tallied(
        input, output, chunk, zstd_level, vendor, synth_chroms, hints, len, spectrum,
    )?;
    tally.report();
    Ok(())
}

/// [`convert_vendor_reader`] returning the facet tally instead of logging it (the seam the unit
/// test counts through).
fn convert_vendor_reader_tallied<S: Into<VendorSpectrum>>(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
    hints: VendorHints,
    len: usize,
    mut spectrum: impl FnMut(usize) -> Result<S>,
) -> Result<FacetTally> {
    if len == 0 {
        bail!("no spectra in {}", input.display());
    }
    let VendorHints {
        instrument,
        data_grid,
        peak_grid,
        index_blocks,
        source_sha1,
        transformations,
        run_metadata,
        keep_zero_runs,
        probe_indices,
        counters,
        chromatograms,
        source_file_params,
        encoding_prescan,
        exact_mz,
        imaging: imaging_hints,
    } = hints;
    let (mut data_grid, mut peak_grid) = (data_grid, peak_grid);
    // `--keep-zero-runs` (or its environment lever) on top of what the lane itself asks for.
    let keep_zero_runs = keep_zero_runs || crate::keep_zero_runs();
    // MALDI imaging from a Bruker `.d` (the TSF lane): each frame's raster position.
    let maldi = imaging::detect(input, false, &[]).and_then(imaging::Detected::bruker);
    refuse_user_pixel_size_without_grid(input, maldi.is_some() || imaging_hints.is_some())?;
    let mut index_blocks = index_blocks;
    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = TmpGuard::new(&tmp);
    let level = ZstdLevel::try_new(zstd_level)
        .map_err(|e| anyhow::anyhow!("invalid zstd level {zstd_level}: {e}"))?;
    // Derive the data-facet schema from a few REAL sample spectra, CHUNK-AWARELY. The writer chunks
    // dense profile arrays into `LargeList`; a scalar schema from a single BinaryArrayMap mismatches
    // and panics the writer on SCIEX/Waters profile data. Probes spread across the run.
    const N_PROBE: usize = 6;
    let step = (len / N_PROBE).max(1);
    let mut probes: Vec<mzdata::spectrum::MultiLayerSpectrum> = Vec::new();
    // The lane's own probe choice first (one spectrum per function), then the stride fills up to
    // the usual six.
    let mut wanted: Vec<usize> = probe_indices.into_iter().filter(|&i| i < len).collect();
    let mut pi = 0usize;
    while pi < len && wanted.len() < N_PROBE {
        if !wanted.contains(&pi) {
            wanted.push(pi);
        }
        pi += step;
    }
    for i in wanted {
        if let Ok(s) = spectrum(i) {
            let s: VendorSpectrum = s.into();
            probes.push(s.spectrum);
        }
    }
    // Pick delta-vs-numpress from the actual m/z values in the probes, not from the extension.
    let mut chunk = refine_chunking(&sample_mz_from(&probes), chunk);
    let len = max_spectra().map_or(len, |m| m.min(len));
    // The encoding pre-scan: a sample written once per arm, each column's smallest arm kept. Only
    // for the delta/numpress chunked layout; a grid facet already stores its own integer axis.
    let mut prescan: Option<(encoding_prescan::Trial, encoding_prescan::IntensityArm, serde_json::Value)> = None;
    let chunk_width = match chunk {
        Some(ChunkingStrategy::NumpressLinear { chunk_size } | ChunkingStrategy::Delta { chunk_size }) => Some(chunk_size),
        _ => None,
    };
    // The lanes without a full pre-scan decide the m/z arm alone, by the default rule
    // (`choose_mz_encoding`); the block goes under the same key.
    let mut mz_block: Option<serde_json::Value> = None;
    let no_grid = data_grid.is_none() && peak_grid.is_none();
    if let Some(width) = chunk_width.filter(|_| encoding_prescan && no_grid) {
        let numpress = matches!(chunk, Some(ChunkingStrategy::NumpressLinear { .. }));
        let sample = prescan_sample(len, &mut spectrum);
        if !sample.is_empty() {
            let started = std::time::Instant::now();
            let int32 = sample.iter().chain(&probes).all(encoding_prescan::intensities_fit_int32);
            // 32-bit m/z (every Waters value): delta returns them exactly, so the lossy arm is not
            // offered — the first half of the default rule.
            let all_32bit = encoding_prescan::all_32bit(sample_mz_values(sample.iter().chain(&probes)));
            let arms = encoding_prescan::Arms::new(numpress && !all_32bit, int32);
            let mut results = Vec::new();
            for (k, trial) in arms.trials().into_iter().enumerate() {
                let (measured, _) = prescan_trial(&sample, &probes, trial, width, level, keep_zero_runs, output, k)
                    .with_context(|| format!("encoding pre-scan trial {k}"))?;
                results.push((trial, measured));
            }
            let chosen = encoding_prescan::choose(&results);
            let points: usize = sample.iter().map(point_count).sum();
            let has_mobility = results.iter().any(|(_, m)| m.ion_mobility > 0);
            log::info!(
                "encoding pre-scan ({} spectra, {points} points, {} trials, {:.1} s): m/z {}; intensity {}{}",
                sample.len(),
                results.len(),
                started.elapsed().as_secs_f64(),
                encoding_prescan::mz_label(chosen.mz),
                encoding_prescan::intensity_label(chosen.intensity),
                if has_mobility {
                    format!("; ion mobility {}", encoding_prescan::encoding_label(chosen.ion_mobility))
                } else {
                    String::new()
                },
            );
            chunk = prescan_chunk(chosen.mz, width);
            let mut block = encoding_prescan::block(&results, chosen, sample.len(), points, has_mobility, int32);
            if numpress && all_32bit {
                block["numpress_linear_excluded"] = encoding_prescan::Basis::ThirtyTwoBit.label().into();
            }
            prescan = Some((chosen, encoding_prescan::best_float_intensity(&results), block));
        }
    } else if no_grid {
        let (chosen, block) = choose_mz_encoding(chunk, &probes, len, &mut spectrum, level, keep_zero_runs, output, exact_mz)?;
        chunk = chosen;
        mz_block = block;
    }
    // A facet under a grid policy takes the reference implementation's chunk grid: one chunk per
    // spectrum for the profile facet (the model is per spectrum), its 50-Th default for the peaks.
    let grid_chunk = |width| Some(ChunkingStrategy::Grid { chunk_size: width, grid: None });
    let data_chunk = if data_grid.is_some() { grid_chunk(GRID_CHUNK_TH) } else { chunk.clone() };
    let peaks_chunk = if peak_grid.is_some() { grid_chunk(GRID_PEAK_CHUNK_TH) } else { chunk };
    // Written once — or twice, when the pre-scan chose int32 intensities and a spectrum then carries
    // one int32 cannot hold exactly: that run is discarded and rewritten with the best float arm.
    let mut int32_fallback: Option<usize> = None;
    let (mut writer, ms1, tally, counted_before, source_tally) = 'attempt: loop {
        let trial = prescan.as_ref().map(|(t, _, _)| *t);
        let int32 = trial.is_some_and(|t| t.intensity.int32);
        let mut schema_probes = probes.clone();
        if int32 {
            schema_probes.iter_mut().for_each(|s| {
                encoding_prescan::intensity_to_int32(s);
            });
        }
        let handle = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let encodings = trial.map_or(DataColumnEncodings::default(), |t| t.encodings());
        let mut builder = vendor_writer_builder(data_chunk.clone(), peaks_chunk.clone(), level, &schema_probes, encodings);
        if let Some(policies) = data_grid.take() {
            builder = builder.add_grid_policies(policies);
        }
        if let Some(policies) = peak_grid.take() {
            builder = builder.add_peak_grid_policies(policies);
        }
        let mut writer = builder.try_build(handle, !keep_zero_runs)?;
        add_processing_metadata(&mut writer);
        if let Some(m) = &maldi {
            enable_bruker_imaging(&mut writer, m)?;
        }
        if let Some(h) = &imaging_hints {
            enable_imaging(&mut writer, h.grid.clone());
        }
        // The `--bruker-sdk` f64 lane shares `bruker_native::build_precursors` and so the MZP band.
        if is_tdf_dir(input) {
            ensure_mzp_cv(&mut writer);
        }
        let mut ms1 = Ms1Chroms::default();
        // Count here, over the written spectra: the probe and sample fetches above went through
        // the same closure and must not show up in the run totals.
        let mut tally = FacetTally::default();
        // The fidelity block's source side. A vendor reader's array types are its own choice, not
        // the file's, so only the points are counted.
        let mut source_tally = fidelity::SourceTally::new(false);
        let counted_before: Vec<usize> = counters.iter().map(|(_, c)| c.load(std::sync::atomic::Ordering::Relaxed)).collect();
        for i in 0..len {
            let VendorSpectrum { spectrum: mut spec, routes } = spectrum(i)?.into();
            if let Some(m) = &maldi {
                m.attach(&mut spec);
            }
            if int32 && !encoding_prescan::intensity_to_int32(&mut spec) {
                let (chosen, fallback, _) = prescan.as_mut().expect("int32 comes from the pre-scan");
                log::warn!(
                    "encoding pre-scan: spectrum {i} ({}) carries an intensity int32 cannot hold \
                     exactly; writing the run again with {} intensities",
                    spec.id(),
                    encoding_prescan::intensity_label(*fallback),
                );
                chosen.intensity = *fallback;
                int32_fallback = Some(i);
                drop(writer);
                continue 'attempt;
            }
            tally.record(routes);
            if synth_chroms {
                ms1.observe(&spec);
            }
            source_tally.observe(&spec);
            writer.write_spectrum(&spec)?;
        }
        break (writer, ms1, tally, counted_before, source_tally);
    };
    if let Some((chosen, _, mut block)) = prescan {
        if let Some(i) = int32_fallback {
            let label = encoding_prescan::intensity_label(chosen.intensity);
            block["chosen"]["intensity"] = label.clone().into();
            block["int32_fallback"] = serde_json::json!({
                "spectrum_index": i,
                "reason": "an intensity that is not an integer in int32 range",
                "intensity": label,
            });
        }
        index_blocks.push(("encoding_prescan".to_string(), block));
    } else if let Some(block) = mz_block {
        index_blocks.push(("encoding_prescan".to_string(), block));
    }
    let chromatogram_transforms = finish_chromatograms(&mut writer, input, &ms1, chromatograms.into_iter(), synth_chroms)?;
    if let Some(hex) = source_sha1 {
        if writer.file_description().source_files.is_empty() {
            let mut sf = SourceFile {
                name: input.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                location: "file://".to_string(),
                id: "sourceFile".to_string(),
                ..Default::default()
            };
            for p in source_file_params {
                sf.add_param(p);
            }
            sf.add_param(run_metadata::sha1_param(hex));
            writer.file_description_mut().source_files.push(sf);
        }
    }
    // The vendor's instrument goes in BEFORE the generic fixup, which resolves
    // `default_instrument_id` against the list it can see: applied afterwards (as until 0.9.12)
    // the fixup saw an empty list and the run pointed at nothing.
    if let Some(cfg) = instrument {
        if writer.instrument_configurations().is_empty() {
            writer.instrument_configurations_mut().insert(0, cfg);
        }
    }
    // What the vendor states about the run, merged onto whatever the lane already set; a naive
    // acquisition time becomes an `acquisition_time` index block rather than a false instant.
    if let Some(meta) = run_metadata {
        if let Some(block) = run_metadata::apply(&mut writer, meta) {
            index_blocks.push(block);
        }
    }
    // One `acquisition_time` block per archive: the lane's own hints may already have stated it.
    if let Some(block) = fixup_run_metadata(&mut writer, input) {
        if !index_blocks.iter().any(|(key, _)| *key == block.0) {
            index_blocks.push(block);
        }
    }
    // A lane that keeps zero runs built the writer with the mask off, so its tally has none to report.
    let mut applied = base_transformations(&writer);
    if let Some(m) = &maldi {
        let (blocks, maldi_applied) = m.index_blocks()?;
        for t in maldi_applied {
            declare(&mut applied, t);
        }
        index_blocks.extend(blocks);
    }
    if let Some(h) = imaging_hints {
        for t in h.transformations {
            declare(&mut applied, t);
        }
        index_blocks.extend(h.blocks);
    }
    for entry in transformations {
        declare(&mut applied, entry);
    }
    // The reader's own counts, grown over the written spectra only.
    for ((entry, counter), before) in counters.iter().zip(counted_before) {
        if counter.load(std::sync::atomic::Ordering::Relaxed) > before {
            declare(&mut applied, *entry);
        }
    }
    // The Shimadzu profile route's pad trim, from the routes of the written spectra.
    if tally.profile_span_trimmed > 0 {
        declare(&mut applied, "shimadzu:span-trim");
        // The pad at the scan-window bounds is off the sqrt grid, so the grid route leaves it out
        // whatever the writer's mask does: say so rather than let the flag look honoured.
        if keep_zero_runs {
            log::warn!(
                "zero runs are kept, but the Shimadzu sqrt-grid route still left the zero pad at \
                 the scan-window bounds out of {} spectra (shimadzu:span-trim); --layout point \
                 stores every point",
                tally.profile_span_trimmed
            );
        }
    }
    applied.extend(chromatogram_transforms);
    index_blocks.extend(partial_marker(input, max_spectra(), len));
    index_blocks.push(transformations_block(&applied));
    index_blocks.push(source_tally.block());
    // No aux: `--image`/`--sdrf` are refused on the native vendor lanes (`run`).
    finish_archive(writer, tmp_guard, output, input, vendor, None, &index_blocks)?;
    Ok(tally)
}

/// Turn a writer into an imaging one for a Bruker MALDI run: the position columns the imzML path
/// writes, the IMS vocabulary, and the grid (pixel counts; pixel size from the beam scan size when
/// there is one).
fn enable_bruker_imaging(writer: &mut MzPeakWriterType<fs::File>, maldi: &bruker_maldi::MaldiInfo) -> Result<()> {
    log::info!("Bruker MALDI imaging: {} frames carry a raster position", maldi.spots.len());
    // `--pixel-size` is applied (or refused) here, before any spectrum is written.
    let (grid, _) = maldi.grid()?;
    enable_imaging(writer, grid);
    Ok(())
}

/// `--pixel-size` on a lane whose run turned out not to be imaging: refused before anything is
/// written, rather than accepted for a grid that is never written.
fn refuse_user_pixel_size_without_grid(input: &Path, imaging: bool) -> Result<()> {
    match imaging::user_pixel_size() {
        Some(u) if !imaging => bail!(
            "--pixel-size {}: {} is not an imaging run (no pixel grid is written for it): there is no grid to size",
            u.text(),
            input.display()
        ),
        _ => Ok(()),
    }
}

/// Turn a writer into an imaging one: the position columns, the IMS vocabulary and the grid.
fn enable_imaging(writer: &mut MzPeakWriterType<fs::File>, grid: mzdata::meta::ScanSettings) {
    writer.spectrum_entry_buffer_mut().add_imaging_position_visitors();
    writer.controlled_vocabularies_mut().push(ControlledVocabulary::IMS.into());
    if let Some(list) = writer.scan_settings_mut() {
        list.push(grid);
    }
}

/// The archive writer every custom vendor reader writes through (grid policies aside). The
/// encoding pre-scan's trial writes use the same builder, so they measure what the run will write.
fn vendor_writer_builder(
    data_chunk: Option<ChunkingStrategy>,
    peaks_chunk: Option<ChunkingStrategy>,
    level: ZstdLevel,
    probes: &[MultiLayerSpectrum],
    encodings: DataColumnEncodings,
) -> MzPeakWriterBuilder {
    MzPeakWriterType::<fs::File>::builder()
        .chunked_encoding(data_chunk)
        .peaks_chunked_encoding(peaks_chunk)
        // Float m/z of a point facet (a grid facet's f64 minority, the lattice's f64 fallback):
        // BYTE_STREAM_SPLIT, no dictionary. Chunk facets are unaffected.
        .shuffle_mz(true)
        // ponytail: chromatograms are POINT layout, never chunked. Passing the spectrum strategy
        // here produced a `chunk` struct with no chunk_start/chunk_end columns, so the chunk builder
        // saw an empty main axis, wrote 0 time and 0 intensity points, and spilled the whole
        // intensity array into an uncompressed `auxiliary_arrays` blob in chromatograms_metadata —
        // losing the time axis outright. 99 of 330 reference archives are affected. A chromatogram
        // is a few thousand points; chunking bought nothing.
        .chromatogram_chunked_encoding(None)
        .buffer_size(buffer_spectra())
        .compression(Compression::ZSTD(level))
        // Both facets need their schema sampled: the data facet from the probes, and — when the
        // peak facet is chunked — the peak facet too, or its buffer declares scalar columns while
        // the chunked writer hands it list-typed ones.
        .sample_array_types_from_spectra(probes.to_vec().into_iter())
        .sample_array_types_for_peaks_from_spectra(probes.to_vec().into_iter())
        .data_column_encodings(encodings)
}

/// The m/z a spectrum hands the writer: its raw arrays' when they hold an m/z array, else its
/// centroid peak set's (a Thermo `.raw` through mzdata), else none (a wavelength spectrum). The
/// peak set is read as the field, not through `peaks()`, whose raw-array dispatch panics on arrays
/// without an m/z array.
fn spectrum_mzs(spec: &MultiLayerSpectrum) -> Vec<f64> {
    match spec.raw_arrays().and_then(|a| a.mzs().ok()) {
        Some(m) => m.to_vec(),
        None => spec.peaks.as_ref().map(|p| p.iter().map(|p| p.mz).collect()).unwrap_or_default(),
    }
}

/// Points in a spectrum's m/z array, or in its centroid peak set without one (0 with neither).
fn point_count(spec: &MultiLayerSpectrum) -> usize {
    match spec.raw_arrays().and_then(|a| a.mzs().ok()) {
        Some(m) => m.len(),
        None => spec.peaks.as_ref().map_or(0, |p| p.len()),
    }
}

/// The spectra the encoding pre-scan writes: four stretches of consecutive spectra spread over the
/// run, each up to 64 spectra or 2 M points. Consecutive, because the writer's row groups are
/// consecutive spectra and dictionaries and zstd windows work within them.
fn prescan_sample<S: Into<VendorSpectrum>>(
    len: usize,
    spectrum: &mut impl FnMut(usize) -> Result<S>,
) -> Vec<MultiLayerSpectrum> {
    const BLOCKS: usize = 4;
    const MAX_SPECTRA: usize = 64;
    const MAX_POINTS: usize = 2_000_000;
    let mut sample = Vec::new();
    for b in 0..BLOCKS {
        let (start, next) = (b * len / BLOCKS, (b + 1) * len / BLOCKS);
        let mut points = 0;
        for i in start..next.min(start + MAX_SPECTRA) {
            // A spectrum the reader cannot return is the write loop's error to report, not ours.
            let Ok(s) = spectrum(i) else { continue };
            let s = s.into().spectrum;
            points += point_count(&s);
            sample.push(s);
            if points >= MAX_POINTS {
                break;
            }
        }
    }
    sample
}

/// The chunking strategy an m/z arm writes with (`None`: the point layout).
fn prescan_chunk(arm: encoding_prescan::MzArm, chunk_size: f64) -> Option<ChunkingStrategy> {
    match arm {
        encoding_prescan::MzArm::Numpress => Some(ChunkingStrategy::NumpressLinear { chunk_size }),
        encoding_prescan::MzArm::Delta(_) => Some(ChunkingStrategy::Delta { chunk_size }),
        encoding_prescan::MzArm::Point => None,
    }
}

/// Write the pre-scan sample under one trial's arms to a scratch archive beside `output` and
/// return each column group's compressed bytes, with the writer's count of delta chunks at risk
/// in the sample (over both facets). The scratch file is removed on return.
fn prescan_trial(
    sample: &[MultiLayerSpectrum],
    probes: &[MultiLayerSpectrum],
    trial: encoding_prescan::Trial,
    chunk_size: f64,
    level: ZstdLevel,
    keep_zero_runs: bool,
    output: &Path,
    k: usize,
) -> Result<(encoding_prescan::Measured, u64)> {
    let convert = |spectra: &[MultiLayerSpectrum]| -> Vec<MultiLayerSpectrum> {
        let mut spectra = spectra.to_vec();
        if trial.intensity.int32 {
            spectra.iter_mut().for_each(|s| {
                encoding_prescan::intensity_to_int32(s);
            });
        }
        spectra
    };
    let path = output.with_extension(format!("mzpeak.prescan{k}.tmp"));
    let guard = TmpGuard::new(&path);
    let handle = fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    let chunk = prescan_chunk(trial.mz, chunk_size);
    let mut writer = vendor_writer_builder(chunk.clone(), chunk, level, &convert(probes), trial.encodings())
        .try_build(handle, !keep_zero_runs)?;
    for spec in convert(sample) {
        writer.write_spectrum(&spec)?;
    }
    let at_risk = writer.spectrum_signal_tally_by_facet().iter().map(|t| t.delta_chunks_at_risk).sum();
    writer.finish_parquet()?.finish().map_err(|e| anyhow!("finalizing the pre-scan archive: {e}"))?;
    let measured = facet_column_bytes(&path)?;
    guard.discard();
    Ok((measured, at_risk))
}

/// Every m/z these spectra hand the writer ([`spectrum_mzs`]), flattened.
fn sample_mz_values<'a>(spectra: impl IntoIterator<Item = &'a MultiLayerSpectrum>) -> impl Iterator<Item = f64> {
    spectra.into_iter().flat_map(spectrum_mzs)
}

/// The default m/z encoding of a chunked facet, from a sample of the run (owner decision D1/D13,
/// principle P2; the rule in [`encoding_prescan::pick_mz`]). `chunk` is the strategy requested so
/// far: only numpress-linear, the default, is open to the rule — an explicit `--no-numpress` is the
/// user's choice and `--layout point` has no chunk — except on a lane that stores m/z exactly
/// (`exact`, the Bruker TSF lane), which never writes numpress and weighs delta against the point
/// layout whether numpress or delta was requested (`--no-numpress` is inert there, and says so).
/// Returns the strategy to write with and the `encoding_prescan` block that says why, or `None`
/// where nothing was decided. The sample is [`prescan_sample`]'s (up to four stretches of 64
/// spectra or 2 M points); the trials are [`prescan_trial`]'s, through the archive writer.
/// `MZPC_ENCODING_PRESCAN=0` skips the rule: numpress as requested, or on an exact lane the point
/// layout without a trial — the one layout exact on any data, so the lane's archive is exact on
/// every path and dropping the vendor's binary copy of the signal (`run`) stays sound.
#[allow(clippy::too_many_arguments)]
fn choose_mz_encoding<S: Into<VendorSpectrum>>(
    chunk: Option<ChunkingStrategy>,
    probes: &[MultiLayerSpectrum],
    len: usize,
    spectrum: &mut impl FnMut(usize) -> Result<S>,
    level: ZstdLevel,
    keep_zero_runs: bool,
    output: &Path,
    exact: bool,
) -> Result<(Option<ChunkingStrategy>, Option<serde_json::Value>)> {
    use encoding_prescan::{Basis, MzArm, MzTrial};
    use mzpeak_prototyping::writer::ColumnEncoding;
    let width = match chunk {
        Some(ChunkingStrategy::NumpressLinear { chunk_size }) => chunk_size,
        Some(ChunkingStrategy::Delta { chunk_size }) if exact => chunk_size,
        _ => return Ok((chunk, None)),
    };
    let delta = Some(ChunkingStrategy::Delta { chunk_size: width });
    if exact && matches!(chunk, Some(ChunkingStrategy::Delta { .. })) {
        log::info!(
            "--no-numpress is inert on this lane: it never writes numpress-linear; delta chunks are weighed against \
             the point layout as by default, and the smaller exact one is written (--layout point selects the point \
             layout outright)"
        );
    }
    // No trial: numpress as requested, or on an exact lane the point layout (exact on any data).
    let untested = if exact { None } else { chunk };
    if !env_flag("MZPC_ENCODING_PRESCAN").unwrap_or(true) {
        return Ok((untested, None));
    }
    let sample = prescan_sample(len, spectrum);
    if sample.is_empty() {
        return Ok((untested, None));
    }
    let points: usize = sample.iter().map(point_count).sum();
    if encoding_prescan::all_32bit(sample_mz_values(sample.iter().chain(probes))) {
        log::info!(
            "m/z encoding: every sampled m/z ({} spectra, {points} points) is a 32-bit value; delta chunks, which return \
             them exactly and are smaller than numpress-linear on such data",
            sample.len()
        );
        return Ok((delta, Some(encoding_prescan::mz_block(sample.len(), points, &[], MzArm::Delta(ColumnEncoding::Writer), Basis::ThirtyTwoBit, exact))));
    }
    let started = std::time::Instant::now();
    let arms = if exact { [MzArm::Delta(ColumnEncoding::Writer), MzArm::Point] } else { [MzArm::Delta(ColumnEncoding::Writer), MzArm::Numpress] };
    let mut trials = Vec::new();
    for (k, arm) in arms.into_iter().enumerate() {
        let trial = encoding_prescan::Trial {
            mz: arm,
            intensity: encoding_prescan::IntensityArm { int32: false, encoding: ColumnEncoding::Writer },
            ion_mobility: ColumnEncoding::Writer,
        };
        let (measured, at_risk) = prescan_trial(&sample, probes, trial, width, level, keep_zero_runs, output, k)
            .with_context(|| format!("m/z encoding trial {k} ({})", encoding_prescan::mz_label(arm)))?;
        // Against numpress only the m/z columns move; against the point layout every column does.
        let bytes = if exact { measured.mz + measured.intensity + measured.ion_mobility } else { measured.mz };
        trials.push(MzTrial { arm, bytes, delta_chunks_at_risk: at_risk });
    }
    let (chosen, basis) = encoding_prescan::pick_mz(&trials, exact);
    log::info!(
        "m/z encoding ({} spectra, {points} points, {:.1} s): {}; {} — {}",
        sample.len(),
        started.elapsed().as_secs_f64(),
        trials.iter().map(|t| format!("{} {} B{}", encoding_prescan::mz_label(t.arm), t.bytes, if t.delta_chunks_at_risk > 0 { format!(" ({} chunks at risk)", t.delta_chunks_at_risk) } else { String::new() })).collect::<Vec<_>>().join(", "),
        encoding_prescan::mz_label(chosen),
        basis.label()
    );
    Ok((prescan_chunk(chosen, width), Some(encoding_prescan::mz_block(sample.len(), points, &trials, chosen, basis, exact))))
}

/// Compressed bytes of the spectrum data and peak facets of an archive, by column group.
fn facet_column_bytes(archive: &Path) -> Result<encoding_prescan::Measured> {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let mut zip = zip::ZipArchive::new(fs::File::open(archive)?)?;
    let mut measured = encoding_prescan::Measured::default();
    for name in ["spectra_data.parquet", "spectra_peaks.parquet"] {
        let Ok(mut entry) = zip.by_name(name) else { continue };
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        drop(entry);
        let reader = SerializedFileReader::new(bytes::Bytes::from(buf))?;
        for rg in reader.metadata().row_groups() {
            for c in rg.columns() {
                measured.add(&c.column_path().string(), c.compressed_size() as u64);
            }
        }
    }
    Ok(measured)
}

/// Convert a Bruker TSF `.d` (line spectra) → mzPeak. Like [`convert_file`] but the reader is the
/// timsrust-tsf-backed [`bruker_tsf::TsfReader`] (mzdata can't read TSF), so the data-facet schema
/// is derived from a sample spectrum's arrays (mirroring the mzdata `sample_array_types_*` path).
fn convert_tsf(
    input: &Path,
    output: &Path,
    chunk: Option<ChunkingStrategy>,
    zstd_level: i32,
    vendor: Option<&vendor::VendorPolicy>,
    synth_chroms: bool,
) -> Result<()> {
    let reader = bruker_tsf::TsfReader::open(input)?;
    // The frames' m/z are stored exactly (owner decision D9, 2026-10-01): the archive then holds
    // the signal `analysis.tsf_bin` holds, and the policy drops that file by default (`run`).
    let hints = VendorHints { exact_mz: true, ..VendorHints::default() };
    convert_vendor_reader(
        input, output, chunk, zstd_level, vendor, synth_chroms, hints,
        reader.len(), |i| reader.spectrum(i),
    )
}

/// The name of the parameter that marked the placeholder row 0.17.0 through 0.18.x wrote for a run
/// without a chromatogram. Archives are no longer written with one (audit #4: the facet is present
/// and empty instead); a reader that finds it on an old archive's row skips the row.
const CHROMATOGRAM_PLACEHOLDER: &str = "placeholder chromatogram";

/// Whether a chromatogram read from an archive is the placeholder row an older converter wrote for a
/// run without one: marked 0.17.0 through 0.18.x, before that an id-less row without a point.
fn is_placeholder_chromatogram(chrom: &Chromatogram) -> bool {
    chrom.params().iter().any(|p| !p.is_controlled() && p.name == CHROMATOGRAM_PLACEHOLDER)
        || (chrom.id().is_empty() && chrom.arrays.get(&ArrayType::TimeArray).is_none_or(|t| t.data_len().unwrap_or(0) == 0))
}

/// The `(total_ion_current, base_peak_intensity)` pair behind the synthesized TIC/BPC chromatograms.
///
/// The rule is: **call exactly what the writer calls, and only diverge where that call cannot
/// answer.** The `total_ion_current` / `base_peak_intensity` COLUMNS come from
/// `SpectrumDetailsBuilder::raw_summaries` in the vendored `writer/visitor.rs`, which is
/// `raw_arrays().fetch_summaries()` falling back to `peaks().fetch_summaries()`. Both branches
/// below are those same calls, so on every lane where mzdata can answer, the chromatogram point is
/// BIT-EQUAL to the column of the same spectrum — including the f32 TIC accumulator mzdata uses.
/// (Re-deriving the sum in f64 is *more accurate* but makes the chromatogram disagree with the
/// column it is supposed to summarize: measured on `waters-xevo-g2s-qtof/QC01`, 85 of 2,281 MS1
/// points drifted, up to ~9 ppm. Agreement is the contract here, not precision.)
///
/// The one place mzdata cannot answer is the grid / ims-compact lanes: `fetch_summaries` zips m/z
/// against intensity and bails to an EMPTY summary when `mzs()` errors, which is exactly what a
/// spectrum with an integer axis (`tof`, `tof_index`) and no `m/z array` does. There — and only
/// there — the intensities are folded directly. Neither a TIC nor a base-peak INTENSITY needs the
/// m/z axis: one is the sum of the samples, the other their maximum.
///
/// The defect this replaces: `observe` used `peaks.base_peak()`, which resolves through mzdata's
/// m/z-keyed summary and folds to `(0, 0)` when no m/z array is present. Every published grid-lane
/// archive therefore shipped a base-peak chromatogram that was zero at every point (timsTOF 2485:
/// max 0 over all 400 points; SCIEX Sample002: zero on 2,371 of 2,372) while the
/// `base_peak_intensity` COLUMN of the same archive was correct. The TIC survived only because
/// summing intensities never needed m/z — so the fix is to compute the base peak the same way.
///
/// Raw arrays win over the peak list, mirroring the writer's precedence, so a dual Shimadzu `.lcd`
/// scan reports its PROFILE trace and not its centroid list — the same thing its metadata row says.
///
/// Note this deliberately does NOT read the explicit MS:1000285/504/505 params the writer reads on
/// the mz-less path: depending on an upstream route to have set them would reintroduce the same
/// class of silent zero the moment a lane forgot to. The two agree by construction instead — each
/// grid route derives those params from the same intensities this folds.
fn chromatogram_summary(spec: &MultiLayerSpectrum) -> (f64, f64) {
    if let Some(arrays) = spec.raw_arrays() {
        // The writer's first choice, verbatim (`raw_summaries` builds exactly this value and calls
        // exactly this method). Empty when `mzs()` errors OR the spectrum is empty.
        let s = mzdata::spectrum::RefPeakDataLevel::<CentroidPeak, DeconvolutedPeak>::RawData(
            arrays,
        )
        .fetch_summaries();
        if s.count > 0 {
            return (s.tic as f64, s.base_peak.intensity as f64);
        }
        if let Ok(inten) = arrays.intensities() {
            if !inten.is_empty() {
                // Signal on a non-m/z axis: mzdata gave up, fold the samples ourselves. One pass,
                // one read of each. The sum accumulates in f64 (an f32 accumulator loses the tail
                // of a 500k-point profile spectrum); the max stays in f32, where it is an exact
                // copy of the winning sample rather than a widened one.
                // Seeded at 0.0 like mzdata (peaks.rs `(0.0, (0.0, 0.0f32, 0))`) and filtered to
                // finite samples like `summarize_points`, so this branch answers exactly as the
                // other two would on the same input. Seeding at `f32::MIN` instead would write
                // that sentinel into the BPC for an all-NaN spectrum whose column says NULL.
                let (tic, base) = inten
                    .iter()
                    .filter(|v| v.is_finite())
                    .fold((0.0f64, 0.0f32), |(sum, max), &v| {
                        (sum + v as f64, if v > max { v } else { max })
                    });
                return (tic, base as f64);
            }
        }
    }
    // No raw arrays, or a genuinely empty one: the peak list is the writer's fallback too. An empty
    // spectrum yields (0, 0), which matches the null its metadata row stores.
    let s = spec.peaks().fetch_summaries();
    (s.tic as f64, s.base_peak.intensity as f64)
}

/// Accumulates the per-MS1-spectrum TIC (summed intensity) and base-peak intensity vs. retention
/// time, so the converter can synthesize standard TIC + base-peak chromatograms. Populated during the
/// spectrum write loop (one pass, no re-read); MS2+ spectra are ignored.
#[derive(Default)]
struct Ms1Chroms {
    time: Vec<f64>,
    tic: Vec<f64>,
    bpc: Vec<f64>,
    /// Which spectrum kinds were written: the basis of `file_description.contents` on the native
    /// lanes (the mzML lane inherits ProteoWizard's list and keeps it).
    saw_ms1: bool,
    saw_msn: bool,
    saw_centroid: bool,
    saw_profile: bool,
}

impl Ms1Chroms {
    fn observe(&mut self, spec: &MultiLayerSpectrum) {
        if spec.ms_level() == 1 {
            self.saw_ms1 = true;
        } else {
            self.saw_msn = true;
        }
        match spec.signal_continuity() {
            mzdata::spectrum::SignalContinuity::Centroid => self.saw_centroid = true,
            mzdata::spectrum::SignalContinuity::Profile => self.saw_profile = true,
            _ => {}
        }
        if spec.ms_level() != 1 {
            return;
        }
        let (tic, base_intensity) = chromatogram_summary(spec);
        self.time.push(spec.start_time());
        self.tic.push(tic);
        self.bpc.push(base_intensity);
    }

    fn is_empty(&self) -> bool {
        self.time.is_empty()
    }

    /// Write the synthesized TIC and/or base-peak chromatogram — the kinds asked for — their times the
    /// spectrum start times in minutes, their ids `TIC` and `BPC` unless `taken` (the source's
    /// chromatogram ids) holds one ([`free_chromatogram_id`]); each id written is added to `taken`.
    /// Returns how many were written (0 without an MS1 spectrum).
    fn write(&self, writer: &mut MzPeakWriterType<fs::File>, tic: bool, bpc: bool, taken: &mut std::collections::HashSet<String>) -> Result<usize> {
        if self.is_empty() {
            return Ok(0);
        }
        let processing_id = writer.data_processings().iter().rev()
            .find(|p| is_numbered_id(&p.id, CONVERSION_PROCESSING_ID))
            .map(|p| p.id.clone());
        let mark = |chrom: &mut Chromatogram| {
            if let Some(id) = processing_id.as_deref() {
                chrom.params_mut().push(Param::new_key_value(
                    mzpeak_prototyping::param::ENTITY_PROCESSING_PARAM,
                    mzdata::params::Value::String(id.to_owned()),
                ));
            }
        };
        let mut n = 0;
        for (wanted, base, param, values) in [
            (tic, "TIC", Param::builder().name("total ion current chromatogram").curie(curie!(MS:1000235)).build(), &self.tic),
            (bpc, "BPC", Param::builder().name("basepeak chromatogram").curie(curie!(MS:1000628)).build(), &self.bpc),
        ] {
            if !wanted {
                continue;
            }
            let id = free_chromatogram_id(base, taken);
            let mut chrom = synth_chromatogram(&id, param, &self.time, values)?;
            mark(&mut chrom);
            writer.write_chromatogram(&chrom)?;
            taken.insert(id);
            n += 1;
        }
        Ok(n)
    }
}

/// Whether any spectrum of the input states a scan start time. `timed` is how many spectra carried
/// one other than 0 as they were read; mzdata gives a scan without `MS:1000016` the time 0, so a
/// run whose times are all 0 is searched for the term (one streamed byte search that stops at the
/// first mention). Only an mzML or imzML can leave the term out (`searchable`): a vendor reader's
/// times are the vendor's. A run that states none gets no synthesized TIC or base-peak
/// chromatogram: every point of it would sit at time 0 (LA-ESI `Thaliana`: 1,196 points; the
/// PXD001283 bladder: 34,840; both min = max = 0).
fn states_scan_times(input: &Path, read_path: &Path, searchable: bool, timed: usize) -> bool {
    if timed > 0 || !searchable {
        return true;
    }
    imaging::file_mentions(read_path, ["MS:1000016"]).map_or_else(
        |e| {
            log::warn!("scan start times not searched for in {}: {e}", input.display());
            false
        },
        |[t]| t,
    )
}

/// Store a chromatogram's time array in minutes, the unit `chromatograms_data` declares on every
/// lane, and say whether a stored value changed (`chromatogram-time-to-minutes`). The spec leaves a
/// chromatogram's time unit to the writer and recommends minutes, the unit spectrum and wavelength
/// times must have; mzPeakViewer reads every stored chromatogram time as minutes without looking at
/// the declared unit. A time in seconds or milliseconds (ProteoWizard's mzML chromatograms, HyStar's
/// device traces) is divided into minutes as a 64-bit float, which is not bit-exact. An array in
/// minutes is left alone, and so is one that states no unit: the writer labels it minutes as given.
fn chromatogram_time_to_minutes(arrays: &mut BinaryArrayMap) -> Result<bool> {
    let Some(t) = arrays.get_mut(&ArrayType::TimeArray) else { return Ok(false) };
    let per_minute = match t.unit {
        Unit::Second => 60.0,
        Unit::Millisecond => 60_000.0,
        _ => return Ok(false),
    };
    let (minutes, changed) = {
        let stored = t.to_f64().map_err(|e| anyhow::anyhow!("reading chromatogram time: {e}"))?;
        (stored.iter().map(|v| v / per_minute).collect::<Vec<f64>>(), stored.iter().any(|&v| v != 0.0))
    };
    // 64-bit whatever the source's width: a quotient rounded back into 32 bits loses digits (a
    // 32-bit 1 s is 0.016666668 min).
    let mut converted = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new());
    converted.update_buffer(&minutes).map_err(|e| anyhow::anyhow!("encoding chromatogram time: {e}"))?;
    converted.unit = Unit::Minute;
    converted.params = t.params.take();
    *t = converted;
    Ok(changed)
}

fn synth_chromatogram(id: &str, type_param: Param, time: &[f64], intensity: &[f64]) -> Result<Chromatogram> {
    let mut arrays = BinaryArrayMap::new();
    let mut t = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new());
    t.update_buffer(time).map_err(|e| anyhow::anyhow!("encoding chromatogram time: {e}"))?;
    t.unit = Unit::Minute;
    arrays.add(t);
    // Intensity as f32: the mzPeak chromatogram facet stores intensity as Float32 (chunked and point
    // paths alike), so emit f32 to match the schema directly. On the chunked path the writer would
    // coerce f64→f32 anyway; on the point path (custom-schema converters) it would NOT, so emitting
    // f32 here keeps both paths consistent. TIC/base-peak magnitudes fit f32 without loss of meaning.
    let intensity_f32: Vec<f32> = intensity.iter().map(|&v| v as f32).collect();
    let mut i = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
    i.update_buffer(intensity_f32.as_slice()).map_err(|e| anyhow::anyhow!("encoding chromatogram intensity: {e}"))?;
    arrays.add(i);
    let mut descr = ChromatogramDescription { id: id.to_string(), ..Default::default() };
    // Set the typed field, not just the param: the `chromatogram_type` COLUMN is populated from
    // `chromatogram_type()`, and leaving it Unknown makes the writer emit null (previously the
    // abstract MS:1000626 parent) even though we know exactly which chromatogram this is.
    if let Some(curie) = type_param.curie() {
        descr.chromatogram_type = match curie {
            c if c == mzdata::curie!(MS:1000235) => ChromatogramType::TotalIonCurrentChromatogram,
            c if c == mzdata::curie!(MS:1000628) => ChromatogramType::BasePeakChromatogram,
            _ => descr.chromatogram_type,
        };
    }
    descr.add_param(type_param);
    Ok(Chromatogram::new(descr, arrays))
}

/// A chromatogram a vendor library hands over: id and type as the vendor names them, times in
/// SECONDS — the unit the vendor states; `finish_chromatograms` stores minutes and declares the
/// conversion — and intensities in detector counts. Its caller is the Shimadzu lane (Windows).
#[cfg_attr(not(windows), allow(dead_code))]
fn source_chromatogram(id: &str, kind: ChromatogramType, time_seconds: &[f64], intensity: &[f32]) -> Result<Chromatogram> {
    let mut arrays = BinaryArrayMap::new();
    let mut t = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new());
    t.update_buffer(time_seconds).map_err(|e| anyhow::anyhow!("encoding chromatogram time: {e}"))?;
    t.unit = Unit::Second;
    arrays.add(t);
    let mut i = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
    i.update_buffer(intensity).map_err(|e| anyhow::anyhow!("encoding chromatogram intensity: {e}"))?;
    i.unit = Unit::DetectorCounts;
    arrays.add(i);
    let mut descr = ChromatogramDescription { id: id.to_string(), chromatogram_type: kind, ..Default::default() };
    if let Some(p) = chromatogram_type_param(kind) {
        descr.add_param(p);
    }
    Ok(Chromatogram::new(descr, arrays))
}

/// `base`, or the first of `base 2`, `base 3`, … that no chromatogram of `taken` has: the id of a
/// synthesized TIC or base-peak chromatogram. A chromatogram's id is unique (spec: "a unique string
/// identifier"), and through 0.18.0 a source whose selected-ion trace was named `BPC` gained a second
/// `BPC`, the synthesized base-peak chromatogram, in the archive and in the mzML export.
fn free_chromatogram_id(base: &str, taken: &std::collections::HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    (2..).map(|k| format!("{base} {k}")).find(|id| !taken.contains(id)).expect("an unbounded range has a free id")
}

// mzML spectrumRef and mzPeak chromatogram precursor_id use different ID spaces.
// Retain the other format's references by precursor position, including null slots.
const CHROM_SPECTRUM_REFS: &str = "mzML chromatogram precursor spectrum references";
const CHROM_PARENT_REFS: &str = "mzPeak chromatogram precursor references";

fn exchange_chromatogram_references(
    descr: &mut ChromatogramDescription, store_key: &str, restore_key: &str,
    resolves: impl Fn(&str) -> bool,
) -> usize {
    let mut stored: Vec<Option<String>> = Vec::with_capacity(descr.precursor.len());
    for precursor in &mut descr.precursor {
        stored.push(precursor.precursor_id.take());
    }
    // A user parameter that merely shares the name is left intact.
    for (index, param) in descr.params.iter().enumerate() {
        if param.is_controlled() || param.name != restore_key {
            continue;
        }
        let Ok(ids) = serde_json::from_str::<Vec<Option<String>>>(&param.value.to_string()) else { continue };
        if ids.len() != descr.precursor.len() {
            continue;
        }
        for (precursor, id) in descr.precursor.iter_mut().zip(ids) {
            precursor.precursor_id = id.filter(|id| resolves(id));
        }
        descr.params.remove(index);
        break;
    }
    let count = stored.iter().flatten().count();
    if count != 0 {
        let value = serde_json::to_string(&stored).expect("string IDs serialize as JSON");
        descr.add_param(Param::new_key_value(store_key, mzdata::params::Value::String(value)));
    }
    count
}

/// Writers through 0.18 could put an mzML spectrum ID in the chromatogram-parent field.
fn restore_chromatogram_references(
    descr: &mut ChromatogramDescription, spectrum_exists: impl Fn(&str) -> bool,
    chromatogram_exists: impl Fn(&str) -> bool,
) {
    let legacy: Vec<_> = descr.precursor.iter_mut().map(|p| {
        if p.precursor_id.as_deref().is_some_and(|id| spectrum_exists(id) && !chromatogram_exists(id)) {
            p.precursor_id.take()
        } else {
            None
        }
    }).collect();
    exchange_chromatogram_references(descr, CHROM_PARENT_REFS, CHROM_SPECTRUM_REFS, spectrum_exists);
    for (p, old) in descr.precursor.iter_mut().zip(legacy) {
        if p.precursor_id.is_none() {
            p.precursor_id = old;
        }
    }
}

#[cfg(test)]
#[test]
fn legacy_chromatogram_references_follow_the_existing_namespace() {
    use mzdata::spectrum::Precursor;
    let mut d = ChromatogramDescription::default();
    for id in ["scan=5", "both", "other trace"] {
        d.precursor.push(Precursor { precursor_id: Some(id.into()), ..Default::default() });
    }
    restore_chromatogram_references(&mut d, |id| ["scan=5", "both"].contains(&id),
        |id| ["other trace", "both"].contains(&id));
    assert_eq!(d.precursor[0].precursor_id.as_deref(), Some("scan=5"));
    assert!(d.precursor[1..].iter().all(|p| p.precursor_id.is_none()));
    let saved = d.params.iter().find(|p| p.name == CHROM_PARENT_REFS).unwrap();
    assert_eq!(saved.value.to_string(), r#"[null,"both","other trace"]"#);
}

/// Write the chromatogram facet: every chromatogram the source carries — the device traces a Bruker
/// `.d` input records in `chromatography-data.sqlite` ([`bruker_traces`]) among them — and, when
/// `synth` and there were MS1 spectra, a TIC and a base-peak chromatogram summed over those spectra,
/// each only when the source carries no chromatogram of that kind. The source's are never replaced:
/// a LabSolutions mzML export carries one TIC/BPC pair per acquisition event, HyStar its own MS
/// trace, and the run-wide pair that used to stand in for them cannot give them back. The
/// synthesized ones lead the facet, so a source without them reads as before; the source is read in
/// full first, since what it carries decides what is synthesized (a run's chromatograms are small
/// beside its spectra). Every time is stored in minutes ([`chromatogram_time_to_minutes`]; the lanes
/// sample the facet's schema through [`schema_sample_chromatogram`], so the column declares minutes
/// too). Empty runs produce zero-row chromatogram facets. Returns the
/// `transformations` entries the written chromatograms add, for the lane's index block:
/// `chromatogram-time-to-minutes`, the device traces' ([`bruker_traces::Trace`]), and
/// [`INTENSITY_UNIT_AS_PARAMETER`] when a stored intensity is in the unit its parameter names.
fn finish_chromatograms<I: Iterator<Item = Chromatogram>>(
    writer: &mut MzPeakWriterType<fs::File>,
    input: &Path,
    ms1: &Ms1Chroms,
    source: I,
    synth: bool,
) -> Result<Vec<String>> {
    let traces = bruker_traces::read(input).into_iter().map(|t| (t.chromatogram, t.rescaled, t.merged));
    let source: Vec<(Chromatogram, bool, bool)> =
        source.map(|c| (unit_keeping_chromatogram_arrays(readable_chromatogram_arrays(c), false), false, false)).chain(traces).collect();
    let carried = |kind: ChromatogramType| source.iter().filter(|(c, _, _)| c.chromatogram_type() == kind).count();
    let (source_tic, source_bpc) =
        (carried(ChromatogramType::TotalIonCurrentChromatogram), carried(ChromatogramType::BasePeakChromatogram));
    let (want_tic, want_bpc) = (synth && source_tic == 0, synth && source_bpc == 0);
    set_file_contents(writer, ms1, source_tic > 0 || (want_tic && !ms1.is_empty()));
    if ms1.is_empty() || !(want_tic || want_bpc) {
        let mut shared = std::collections::HashMap::new();
        for (chrom, _, _) in &source {
            for (kind, array) in chrom.arrays.iter() {
                let id = array.data_processing_reference();
                let entry = shared.entry(kind.clone()).or_insert(id);
                if *entry != id {
                    *entry = None;
                }
            }
        }
        let declared: std::collections::HashSet<&str> = writer.data_processings().iter().map(|p| p.id.as_str()).collect();
        let shared = shared.into_iter().filter_map(|(kind, id)| {
            id.filter(|id| declared.contains(id)).map(|id| (kind, id.into()))
        }).collect();
        writer.set_chromatogram_array_processing(shared);
    }
    let mut ids: std::collections::HashSet<String> = source.iter().map(|(c, _, _)| c.id().to_string()).collect();
    let synthesized = ms1.write(writer, want_tic, want_bpc, &mut ids)?;
    let mut n = synthesized;
    let mut applied: Vec<String> = Vec::new();
    let mut spectrum_refs = 0usize;
    for (mut chrom, rescaled, merged) in source {
        spectrum_refs += exchange_chromatogram_references(chrom.description_mut(), CHROM_SPECTRUM_REFS, CHROM_PARENT_REFS, |id| ids.contains(id));
        let to_minutes = chromatogram_time_to_minutes(&mut chrom.arrays)?;
        writer.write_chromatogram(&chrom)?;
        n += 1;
        for (done, entry) in [
            (to_minutes, "chromatogram-time-to-minutes"),
            (rescaled, "bruker:trace-unit-rescale"),
            (merged, "bruker:trace-sort-dedup"),
            (intensity_unit_is_a_parameter(&chrom), INTENSITY_UNIT_AS_PARAMETER),
        ] {
            if done {
                declare(&mut applied, entry);
            }
        }
    }
    let carried_note = if synth && !ms1.is_empty() && source_tic + source_bpc > 0 {
        format!("; the source carries {source_tic} TIC and {source_bpc} base-peak chromatogram(s), stored as they are")
    } else {
        String::new()
    };
    // None at all leaves the chromatogram facets present and empty (the writer emits them anyway).
    log::info!("chromatograms: {synthesized} synthesized + {} from source = {n}{carried_note}", n - synthesized);
    if spectrum_refs > 0 {
        log::info!(
            "{spectrum_refs} chromatogram precursor(s) name a spectrum (spectrumRef), not a chromatogram: a chromatogram \
             precursor's `precursor_id` is a chromatogram id, so each is kept as the chromatogram parameter \
             {CHROM_SPECTRUM_REFS:?} and the mzML export writes it back"
        );
    }
    Ok(applied)
}

/// Is this `source_files[].location` a filesystem path (in any spelling) rather than a genuine
/// remote locator? Anything that is not a non-`file` URL scheme is one: `file:///…`, `file:////…`
/// (mzdata's Thermo reader writes the canonical parent DIRECTORY this way), a bare absolute path,
/// a Windows drive path, an empty string.
fn is_filesystem_location(location: &str) -> bool {
    let scheme_len = location.find("://").unwrap_or(0);
    scheme_len == 0 || location[..scheme_len].eq_ignore_ascii_case("file")
}

/// Does a `run.id` look like a path the reader copied from the input's location — an absolute or
/// relative path, or a Windows drive spelling — rather than a run name?
fn is_path_shaped_run_id(id: &str) -> bool {
    id.contains(['/', '\\'])
        || (id.len() >= 2 && id.as_bytes()[1] == b':' && id.as_bytes()[0].is_ascii_alphabetic())
}

/// Fill required `ms_run` fields the source mzML/imzML may have left implicit, so the mzPeak index
/// schema validates, and normalise what the readers put there. Discipline (from mzML2mzPeak): only
/// ever fills a `None`/empty — a source-declared value is left verbatim — with two deliberate
/// exceptions, both provenance rather than data: an operator filesystem path is reduced to the bare
/// `file://` authority / the input stem (the path travels with every distributed archive and says
/// nothing about the run), and a `default_instrument_id` that points at no configuration is
/// clamped or cleared (a dangling foreign key fails the spec's semantic invariants). Faithful values
/// only (real source stem / real list entry / the input file as its own source).
/// `file_description.contents` from what was actually written: `MS1 spectrum` / `MSn spectrum`, the
/// two terms ProteoWizard states. Only when the lane said nothing more specific than the generic
/// parent term (or nothing at all) — an inherited list (the mzML lane) is kept verbatim.
fn set_file_contents(target: &mut impl MSDataFileMetadata, seen: &Ms1Chroms, tic_written: bool) {
    let contents = &mut target.file_description_mut().contents;
    let only_generic = contents.iter().all(|p| p.curie() == Some(curie!(MS:1000294)));
    if !only_generic || (!seen.saw_ms1 && !seen.saw_msn) {
        return;
    }
    contents.retain(|p| p.curie() != Some(curie!(MS:1000294)));
    // The terms ProteoWizard lists for a file: the spectrum kinds, their representation, and the
    // TIC chromatogram when one is written.
    if seen.saw_ms1 {
        contents.push(Param::builder().name("MS1 spectrum").curie(curie!(MS:1000579)).build());
    }
    if seen.saw_msn {
        contents.push(Param::builder().name("MSn spectrum").curie(curie!(MS:1000580)).build());
    }
    if seen.saw_centroid {
        contents.push(Param::builder().name("centroid spectrum").curie(curie!(MS:1000127)).build());
    }
    if seen.saw_profile {
        contents.push(Param::builder().name("profile spectrum").curie(curie!(MS:1000128)).build());
    }
    if tic_written {
        contents.push(Param::builder().name("total ion current chromatogram").curie(curie!(MS:1000235)).build());
    }
}

/// The run metadata a vendor DIRECTORY input states in its side files, readable on any host:
/// Bruker TDF/TSF `.d` (`GlobalMetadata`), Bruker BAF `.d` (its digested members; the run facts
/// live in the baf2sql cache and arrive through the lane's hints), Agilent `.d` (`AcqData` XML).
/// Waters `.raw` is handled by its lane through `VendorHints`.
fn vendor_dir_metadata(input: &Path) -> Option<run_metadata::VendorRunMetadata> {
    if !input.is_dir() {
        return None;
    }
    if vendor::bruker_sqlite(input).is_some() {
        return vendor::bruker_run_metadata(input);
    }
    // After the SQLite check: a BAF `.d` can hold a 0-byte `analysis.tdf` stub (NreB_PAS_DECONV),
    // which `bruker_sqlite` already passes over.
    if let Some(members) = vendor::bruker_baf_members(input) {
        return Some(members);
    }
    agilent_meta::read(input)
}

/// ProteoWizard writes ids as XML names and escapes each byte a name may not hold as `_x00hh_`
/// ([`pwiz_id`]: `Experiment_x0020_1`, `_x0032_0090101…` for a leading digit). An mzPeak id is a
/// plain string, so the mzML and imzML lanes decode them on copy: `run.id`, and the software ids
/// together with the processing methods and instrument configurations that name them. Called for
/// those readers only: the Thermo and TDF readers name the run after the file, which nothing
/// escaped. Not part of [`fixup_run_metadata`], which the mzML exports share: an mzML id must stay
/// an XML name, and ProteoWizard's escaped form is one.
fn decode_pwiz_ids(target: &mut impl MSDataFileMetadata) {
    if let Some(run) = target.run_description_mut() {
        run.id = run.id.as_deref().map(pwiz_id::decode);
    }
    for sw in target.softwares_mut() {
        sw.id = pwiz_id::decode(&sw.id);
    }
    for dp in target.data_processings_mut() {
        for m in dp.methods.iter_mut() {
            m.software_reference = pwiz_id::decode(&m.software_reference);
        }
    }
    for ic in target.instrument_configurations_mut().values_mut() {
        ic.software_reference = pwiz_id::decode(&ic.software_reference);
    }
}

/// The input itself as a source file, under `id`: its name and, for a single file, its SHA-1.
fn input_source_file(input: &Path, id: String) -> SourceFile {
    // `name` identifies the source; the directory it happened to sit in on the converting
    // machine is not provenance, it is the operator's filesystem — and it would travel with
    // every distributed archive. Record the bare `file://` authority instead of an absolute path.
    let location = "file://".to_string();
    let name = input.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut sf = SourceFile { name, location, id, ..Default::default() };
    // MS:1000569 SHA-1 of the source, as msconvert records it: the digest, not the path, is the
    // provenance that survives distribution. Single files only — a `.d` directory has no
    // single byte stream to digest, and hashing one arbitrary member would be a false claim.
    if input.is_file() {
        match embed_aux::sha1_hex(input) {
            Ok(hex) => sf.add_param(run_metadata::sha1_param(hex)),
            Err(e) => log::warn!("could not digest {}: {e}", input.display()),
        }
    }
    sf
}

/// Normalise the run metadata every lane writes and merge in what a vendor directory states.
/// Returns the `acquisition_time` index block when that directory states only a wall clock without
/// a zone (`run_metadata::apply`): an archive lane writes it into the index, and an mzML output
/// writes the clock as the run's `startTimeStamp`, zone-less as stated ([`mzml_run`]; through
/// 0.17.0-rc.1 it was left out with a warning). Through 0.11.5 the block was dropped here, so an
/// unzoned Bruker or Agilent clock left no trace on the lanes that rely on this fixup.
#[must_use]
fn fixup_run_metadata(target: &mut impl MSDataFileMetadata, input: &Path) -> Option<(String, serde_json::Value)> {
    // 0. Provenance hygiene on what the reader ALREADY copied. Step 1 below sanitises only the
    // entry it synthesises itself; mzdata's Thermo reader writes the converting machine's parent
    // directory into `location`, and its TDF reader the full `.d` path into `run.id`, so twelve
    // published archives carried `/Users/…`. `name` (+ the SHA-1 param) is the provenance; the
    // directory is the operator's filesystem.
    for sf in target.file_description_mut().source_files.iter_mut() {
        if sf.location != "file://" && is_filesystem_location(&sf.location) {
            sf.location = "file://".to_string();
        }
    }
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).filter(|s| !s.is_empty());
    if let Some(run) = target.run_description_mut() {
        if run.id.as_deref().is_some_and(is_path_shaped_run_id) {
            run.id = stem.clone();
        }
    }

    // 1. What the vendor directory states about the run — instrument model/serial, acquisition
    // time, software, sample, the source members with their digests — merged onto whatever the
    // reader already set. Bruker used to be special-cased here; the same seam now serves every
    // vendor directory the host can read. Only what the file states is asserted: no ion source or
    // detector is guessed (a wrong `MS:1000008` child is worse than an absent one).
    let naive_time_block = vendor_dir_metadata(input).and_then(|meta| run_metadata::apply(target, meta));

    // 1b. Ensure at least one source_file (the input itself) so default_source_file_id can resolve
    //     — only when no member was stated above.
    if target.file_description().source_files.is_empty() {
        target.file_description_mut().source_files.push(input_source_file(input, "sourceFile".to_string()));
    }

    // 2. default_source_file_id / default_data_processing_id ← first list entry, when unset.
    let first_sf = target.file_description().source_files.first().map(|sf| sf.id.clone());
    let first_dp = target.data_processings().first().map(|dp| dp.id.clone());
    // The spec's run block REQUIRES an integer `default_instrument_configuration_id` (mzPeak-specification
    // `schema/ms_run.json`: required, `"type": "integer"`), so a run without an instrument record
    // gets an EMPTY configuration `0` to point at — what mzML does too (`instrumentConfigurationList`
    // needs one entry; msconvert writes a bare one for an unknown instrument). 0.10.0 wrote `null`
    // instead ("a null is honest, a dangling 0 is a schema violation"); the validator's
    // `index_schema_valid` / `meta_run_valid` refused the three instrument-less corpus archives
    // rebuilt under it, and the null was the schema violation. The dangling `0` of the eighteen
    // pre-0.10.0 Waters/SCIEX archives is still fixed: the id now resolves to a real (empty) entry.
    if target.instrument_configurations().is_empty() {
        target
            .instrument_configurations_mut()
            .insert(0, InstrumentConfiguration { id: 0, ..Default::default() });
    }
    let instr_ids: Vec<u32> = target.instrument_configurations().keys().copied().collect();
    let first_instr = instr_ids.iter().copied().min();
    if let Some(run) = target.run_description_mut() {
        if run.default_source_file_id.is_none() {
            run.default_source_file_id = first_sf;
        }
        if run.default_data_processing_id.is_none() {
            run.default_data_processing_id = first_dp;
        }
        if run.id.as_deref().unwrap_or("").is_empty() {
            run.id = Some(stem.unwrap_or_else(|| "run".to_string()));
        }
        // Every emitted reference must resolve: fill an absent one from the list (never empty
        // after the step above), and clamp an inherited one (mzdata's readers hand us `Some(0)`
        // regardless) onto a real configuration.
        match run.default_instrument_id {
            Some(id) if instr_ids.contains(&id) => {}
            _ => run.default_instrument_id = first_instr,
        }
    }
    naive_time_block
}

/// The run `startTimeStamp` of an mzML or imzML source that mzdata did not keep, read for every
/// lane: mzdata reads the attribute as RFC 3339 and, when that fails, logs an ERROR and drops it.
/// `stamp` is the attribute as the header states it ([`mzml_refs::DanglingRefs::start_time_stamp`]).
/// A stamp with an offset becomes `run.start_time` — an offset without its colon included (`+0200`,
/// ISO 8601's basic form, which xsd:dateTime does not allow; [`run_metadata::parse_vendor_time`]) —
/// and nothing is returned, as when the run already has a time. One without an offset gives the
/// `acquisition_time` block the Waters and SciEX lanes write for an unzoned clock
/// ([`run_metadata::apply`]). One that is not read as a date-time (a date alone, free text) is the
/// error, which names the source for the caller's warning.
fn read_start_time_stamp(
    target: &mut impl MSDataFileMetadata,
    stamp: &str,
    format: &'static str,
) -> std::result::Result<Option<(String, serde_json::Value)>, &'static str> {
    if target.run_description().and_then(|r| r.start_time).is_some() {
        return Ok(None);
    }
    let source = if format == "imzML" { "imzML run startTimeStamp" } else { "mzML run startTimeStamp" };
    match run_metadata::parse_vendor_time(stamp, source) {
        Ok(t) => Ok(run_metadata::apply(target, run_metadata::VendorRunMetadata { start_time: Some(t), ..Default::default() })),
        Err(_) => Err(source),
    }
}

/// [`read_start_time_stamp`] for an archive: `2009-08-11T15:59:44`, a wall clock without a UTC
/// offset, left an archive with no `run.start_time` and no trace of the stamp (five corpus imzML
/// units). The block is returned for the caller to add to the index; a stamp that is not read as a
/// date-time is kept verbatim in that block as `stated`, with no `wall_clock` and no `zone`.
#[must_use]
fn mzml_start_time(target: &mut impl MSDataFileMetadata, stamp: Option<&str>, format: &'static str) -> Option<(String, serde_json::Value)> {
    let stamp = stamp?;
    match read_start_time_stamp(target, stamp, format) {
        Ok(block) => block,
        Err(source) => {
            log::warn!(
                "{source} {stamp:?} is not a date-time this converter reads; run.start_time stays null and \
                 the text is kept as `stated` in the `acquisition_time` index block"
            );
            // No `zone`: text that was not read states neither a zone nor the lack of one.
            Some((
                "acquisition_time".to_string(),
                serde_json::json!({
                    "stated": stamp,
                    "source": source,
                    "note": "not an xsd:dateTime this converter reads; kept as the source states it"
                }),
            ))
        }
    }
}

/// [`read_start_time_stamp`] for an mzML output: the clock without a zone the export's own
/// `startTimeStamp` is to state ([`prepare_mzml_header`]'s `wall_clock`) — the stamp as the source
/// writes it, which is an `xs:dateTime` already, else the clock as an archive's block would hold it.
/// A stamp with an offset is the run's `start_time` by now and is written from there; one that is
/// no date-time is not written, and the warning says so.
#[must_use]
fn mzml_start_clock(target: &mut impl MSDataFileMetadata, stamp: Option<&str>, format: &'static str) -> Option<String> {
    let stamp = stamp?;
    match read_start_time_stamp(target, stamp, format) {
        Ok(block) => {
            let (_, block) = block?;
            let stated = stamp.trim();
            if is_unzoned_xs_date_time(stated) {
                Some(stated.to_string())
            } else {
                block["wall_clock"].as_str().map(str::to_string)
            }
        }
        Err(source) => {
            log::warn!("{source} {stamp:?} is not a date-time this converter reads; the export's startTimeStamp is not written");
            None
        }
    }
}

/// Is `clock` an `xs:dateTime` without a zone (`2009-08-11T15:59:44`, fractional seconds allowed)?
fn is_unzoned_xs_date_time(clock: &str) -> bool {
    chrono::NaiveDateTime::parse_from_str(clock, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
}

/// [`fixup_run_metadata`] for an mzML output, after recording this conversion
/// ([`add_mzml_conversion_step`]) — first, so the default processing it resolves exists — and then
/// what an mzML asks of the model beyond an archive: a processing method that names no software
/// names [`mzml_refs::UNSTATED_SOFTWARE`] ([`state_unstated_software`]), and every id is an XML name
/// ([`encode_xml_ids`]). Returns the run as the header is to state it ([`mzml_run`]): mzdata's writer
/// states none of it, so the lane hands it to the header sink ([`prepare_mzml_header`]).
///
/// `wall_clock` is a start time the lane's source states WITHOUT a zone (an mzML's own
/// `startTimeStamp`, an archive's `acquisition_time` block); a vendor directory's unzoned clock
/// ([`fixup_run_metadata`]'s block) comes first. The run model holds only a zoned `start_time`
/// (`DateTime<FixedOffset>`), but `startTimeStamp` is an `xs:dateTime`, which has the zone-less
/// form: the clock is written as stated. Through 0.17.0-rc.1 no export wrote a `startTimeStamp` at
/// all, and an unzoned vendor clock was named in a warning and left out.
#[must_use]
fn fixup_mzml_run_metadata(w: &mut impl MSDataFileMetadata, input: &Path, wall_clock: Option<String>) -> mzml_header::Run {
    add_mzml_conversion_step(w);
    let vendor_clock = fixup_run_metadata(w, input).and_then(|(_, block)| block["wall_clock"].as_str().map(str::to_string));
    state_unstated_software(w);
    encode_xml_ids(w);
    cv_params_first(w);
    drop_untyped_components(w);
    mzml_run(w, vendor_clock.or(wall_clock))
}

/// An mzML component is a `<source>`, an `<analyzer>` or a `<detector>`: one of unknown type has no
/// element, and mzdata's writer panics on it. No lane of this tool writes one; an archive from
/// elsewhere may hold one, and its export leaves it out and says so.
fn drop_untyped_components(target: &mut impl MSDataFileMetadata) {
    let mut dropped = 0usize;
    for ic in target.instrument_configurations_mut().values_mut() {
        let held = ic.components.len();
        ic.components.retain(|c| c.component_type != mzdata::meta::ComponentType::Unknown);
        dropped += held - ic.components.len();
    }
    if dropped > 0 {
        log::warn!("{dropped} instrument component(s) of unknown type have no mzML element; not written");
    }
}

/// The schema's order inside every header element: `cvParam`s, then `userParam`s. mzdata's writer
/// prints a list as it stands, and an archive's lists stand as its lanes built them — this
/// conversion's own method holds its `conversion options` userParam before the terms added after it.
fn cv_params_first(target: &mut impl MSDataFileMetadata) {
    fn order(params: &mut [Param]) {
        params.sort_by_key(|p| !p.is_controlled());
    }
    target.softwares_mut().iter_mut().for_each(|sw| order(&mut sw.params));
    target.data_processings_mut().iter_mut().flat_map(|dp| dp.methods.iter_mut()).for_each(|m| order(&mut m.params));
    for ic in target.instrument_configurations_mut().values_mut() {
        order(&mut ic.params);
        ic.components.iter_mut().for_each(|c| order(&mut c.params));
    }
    target.samples_mut().iter_mut().for_each(|sample| order(&mut sample.params));
    let description = target.file_description_mut();
    order(&mut description.contents);
    description.source_files.iter_mut().for_each(|sf| order(&mut sf.params));
}

/// The header step of all four mzML lanes, on the writer itself: [`fixup_mzml_run_metadata`], the
/// same id rule for the writer's scan settings (its metadata trait does not reach them) — an entry's
/// source file references are kept where the export lists the file — and the run handed to the
/// header sink through `run` ([`mzml_sink`]). Call it once the writer holds the source's metadata
/// and before its first spectrum.
fn prepare_mzml_header(w: &mut mzdata::io::mzml::MzMLWriter<Box<dyn Write>>, input: &Path, wall_clock: Option<String>, run: &mzml_header::RunCell) {
    let stated = fixup_mzml_run_metadata(w, input, wall_clock);
    let listed: std::collections::HashSet<String> = w.file_description().source_files.iter().map(|sf| sf.id.clone()).collect();
    let mut unlisted = 0usize;
    for settings in w.scan_settings.iter_mut() {
        settings.id = pwiz_id::encode(&settings.id);
        let stated = settings.source_file_refs.len();
        settings.source_file_refs = settings.source_file_refs.iter().map(|r| pwiz_id::encode(r)).filter(|r| listed.contains(r)).collect();
        unlisted += stated - settings.source_file_refs.len();
    }
    if unlisted > 0 {
        log::warn!("{unlisted} source file reference(s) of the scan settings name a file the export does not list; not written");
    }
    *run.borrow_mut() = Some(stated);
}

/// The run of an mzML export as its `<run>` start tag states it, from the run description
/// [`fixup_run_metadata`] completed: its id, its default instrument configuration under the name
/// mzdata's writer gives it, its default source file — the SOURCE's default, where mzdata's writer
/// names the first file listed — and its start time: the zoned `start_time` in RFC 3339 (`Z` for
/// UTC, fractional seconds as stated), else `wall_clock` when it is an `xs:dateTime` without a zone.
fn mzml_run(w: &impl MSDataFileMetadata, wall_clock: Option<String>) -> mzml_header::Run {
    let run = w.run_description().cloned().unwrap_or_default();
    let start_time_stamp = match (run.start_time, wall_clock) {
        (Some(t), _) => Some(t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
        (None, Some(clock)) if is_unzoned_xs_date_time(&clock) => {
            log::info!("acquisition time {clock} states no time zone; written as the run's startTimeStamp without one, as stated");
            Some(clock)
        }
        (None, Some(clock)) => {
            log::warn!("acquisition time {clock:?} is not an xs:dateTime; the run's startTimeStamp is not written");
            None
        }
        (None, None) => None,
    };
    mzml_header::Run {
        id: run.id.unwrap_or_default(),
        default_instrument_configuration: run.default_instrument_id.map(mzml_instrument_id),
        start_time_stamp,
        default_source_file: run.default_source_file_id,
    }
}

/// The id mzdata's mzML writer gives instrument configuration `n` (its private `instrument_id`).
fn mzml_instrument_id(n: u32) -> String {
    format!("IC{}", u64::from(n) + 1)
}

/// mzML requires a `processingMethod` to name a `software` (`softwareRef`, an `xs:IDREF`), where an
/// archive's `software_reference` may be empty — a reference the source could not resolve is
/// stored that way ([`mzml_refs`]). Such a method names [`mzml_refs::UNSTATED_SOFTWARE`], declared
/// once, with no version and no term: the list then says that the software is not stated rather
/// than crediting the step to one that is. An instrument configuration's empty reference needs no
/// entry: the element is optional and the header sink leaves it out.
fn state_unstated_software(target: &mut impl MSDataFileMetadata) {
    const ID: &str = mzml_refs::UNSTATED_SOFTWARE;
    if !target.data_processings().iter().flat_map(|dp| &dp.methods).any(|m| m.software_reference.is_empty()) {
        return;
    }
    if !target.softwares().iter().any(|s| s.id == ID) {
        target.softwares_mut().push(Software::new(ID.into(), String::new(), Vec::new()));
    }
    for method in target.data_processings_mut().iter_mut().flat_map(|dp| dp.methods.iter_mut()) {
        if method.software_reference.is_empty() {
            method.software_reference = ID.to_string();
        }
    }
}

/// Every id of an mzML header is an `xs:ID`, an XML name: the run's, and each source file's,
/// sample's and software's, with the references that name them. An archive holds plain strings
/// (`MRM Neg C5`, sample `1`, software `Bruker otofControl`; the mzML lanes decode ProteoWizard's
/// escapes on import, [`decode_pwiz_ids`]) and the vendor readers name the run after the file
/// (`20181203_Capan2_1`), so each is escaped the way ProteoWizard escapes it
/// ([`pwiz_id::encode`]); an id that is a name already — every id of a well-formed mzML source —
/// stays as it is. Through 0.17.0-rc.1 the run id was mzdata's constant `1`, which is not a name
/// either. Instrument configurations are numbered, and written `IC<n+1>` by mzdata. A data
/// processing's id is written as stated: no lane makes one up that is not a name (a source's are
/// its own XML ids, this tool's are `mzpeak_convert_…`), and arrays name it too
/// (`dataProcessingRef`), so changing it here alone would leave those naming nothing. Ids are not
/// made unique ACROSS the lists, which the schema's `xs:ID` also asks: ProteoWizard's own UNIFI
/// files name a source file and a software `UNIFI`, and the export states both as the source does.
fn encode_xml_ids(target: &mut impl MSDataFileMetadata) {
    use pwiz_id::encode;
    for sw in target.softwares_mut() {
        sw.id = encode(&sw.id);
    }
    for m in target.data_processings_mut().iter_mut().flat_map(|dp| dp.methods.iter_mut()) {
        m.software_reference = encode(&m.software_reference);
    }
    for ic in target.instrument_configurations_mut().values_mut() {
        ic.software_reference = encode(&ic.software_reference);
    }
    for sf in target.file_description_mut().source_files.iter_mut() {
        sf.id = encode(&sf.id);
    }
    for sample in target.samples_mut() {
        sample.id = encode(&sample.id);
    }
    if let Some(run) = target.run_description_mut() {
        for id in [&mut run.id, &mut run.default_source_file_id].into_iter().flatten() {
            *id = encode(id);
        }
    }
}

/// A spectrum's `sourceFileRef` parameter ([`mzml_refs::SOURCE_FILE_REF`]: the attribute of an mzML
/// or imzML `<spectrum>`, which mzdata's writer has no place for and writes as a `userParam`) names
/// a source file by its id, and an mzML output lists that file under the id [`encode_xml_ids`]
/// gives it: the parameter's value is escaped the same way, so it names an entry of the export's
/// own `sourceFileList` on both routes — the direct export lists the source's files, the export of
/// an archive the files the archive's index lists. An id that is an XML name already, as every id
/// of an mzML source is, stays as stated.
fn encode_source_file_ref(descr: &mut mzdata::spectrum::SpectrumDescription) {
    for p in descr.params.iter_mut().filter(|p| !p.is_controlled() && p.name == mzml_refs::SOURCE_FILE_REF) {
        let id = p.value.to_string();
        let name = pwiz_id::encode(&id);
        if name != id {
            p.value = mzdata::params::Value::String(name);
        }
    }
}

/// What an mzML scan may name as its instrument configuration: one of the list the header
/// declared. Any other — the null an archive lane stores for a reference it dropped
/// ([`mzml_refs::DanglingRefs::check_scans`]), which mzdata's writer would print as `IC0`, or a
/// number the list does not hold — is written as the run's default, which is what an mzML scan
/// without the attribute means (mzdata's writer always writes the attribute). An archive's reader
/// hands a stored null over as 0, so its export marks those scans first
/// ([`filter::scans_without_configuration`]).
struct MzmlScanConfigurations {
    declared: std::collections::HashSet<u32>,
    default: u32,
    /// Scans naming a number outside the list that no check dropped.
    undeclared: usize,
}

impl MzmlScanConfigurations {
    /// From the metadata the header is written from: after [`prepare_mzml_header`].
    fn of(w: &impl MSDataFileMetadata) -> Self {
        let declared: std::collections::HashSet<u32> = w.instrument_configurations().keys().copied().collect();
        let default = w.run_description().and_then(|r| r.default_instrument_id).or_else(|| declared.iter().copied().min()).unwrap_or(0);
        Self { declared, default, undeclared: 0 }
    }

    fn apply(&mut self, descr: &mut mzdata::spectrum::SpectrumDescription) {
        for scan in descr.acquisition.scans.iter_mut() {
            let n = scan.instrument_configuration_id;
            if !self.declared.contains(&n) {
                self.undeclared += usize::from(n != mzpeak_prototyping::writer::NO_INSTRUMENT_CONFIGURATION);
                scan.instrument_configuration_id = self.default;
            }
        }
    }

    fn report(&self) {
        if self.undeclared > 0 {
            log::warn!(
                "{} scan(s) name an instrument configuration the header does not declare; written under the run's default",
                self.undeclared
            );
        }
    }
}

/// The software id this tool records itself under.
const OWN_SOFTWARE_ID: &str = "mzpeak-convert";

/// Is `id` `base` itself, or `base` under the numeric suffix [`free_id`] gives a second entry
/// (`base_2`)?
fn is_numbered_id(id: &str, base: &str) -> bool {
    id == base
        || id.strip_prefix(base).and_then(|rest| rest.strip_prefix('_')).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `base`, or the first of `base_2`, `base_3`, … that `taken` does not hold; `taken` then holds it.
fn free_id(base: &str, taken: &mut std::collections::HashSet<String>) -> String {
    let id = std::iter::once(base.to_string())
        .chain((2u32..).map(|n| format!("{base}_{n}")))
        .find(|id| !taken.contains(id))
        .expect("an unbounded sequence holds a free id");
    taken.insert(id.clone());
    id
}

/// The ids in use among a model's software and processing entries: one namespace, as in an mzML.
fn software_and_processing_ids(target: &impl MSDataFileMetadata) -> std::collections::HashSet<String> {
    target.softwares().iter().map(|s| s.id.clone()).chain(target.data_processings().iter().map(|dp| dp.id.clone())).collect()
}

/// The software entry for THIS version of the tool, as every lane that records a step references
/// it: the entry a source written by this very version already holds (`mzpeak-convert`, or
/// `mzpeak-convert_2` where an older version took the plain id), else a new one under a free id.
/// So a file passed through the tool any number of times lists each version once, and no id twice.
fn own_software(target: &mut impl MSDataFileMetadata, taken: &mut std::collections::HashSet<String>) -> String {
    let version = env!("CARGO_PKG_VERSION");
    if let Some(s) = target.softwares().iter().find(|s| is_numbered_id(&s.id, OWN_SOFTWARE_ID) && s.version == version) {
        return s.id.clone();
    }
    let id = free_id(OWN_SOFTWARE_ID, taken);
    target.softwares_mut().push(Software::new(id.clone(), version.into(), vec![custom_software_name(OWN_SOFTWARE_ID)]));
    id
}

/// Record the step that wrote this mzML as the default processing of both lists: a
/// `dataProcessing` (`mzpeak_convert_to_mzml`) whose last method is software `mzpeak-convert` (this
/// version) doing MS:1000544 `Conversion to mzML`, with the path-free `conversion options` the
/// archive lanes record ([`conversion_options_param`]).
///
/// mzML 1.1 requires one: `dataProcessingList` holds at least one `dataProcessing`, and
/// `spectrumList` and `chromatogramList` must name one in `defaultDataProcessingRef`. mzdata's
/// writer names the list's FIRST entry there, and writes the attribute only when the list is not
/// empty. Through 0.16.0 every export of a raw file (Bruker TDF/TSF/BAF, Thermo, the Windows vendor
/// readers, Agilent profile) and of an archive came out with `<dataProcessingList count="0">` and
/// no default, which OpenMS 3.5 refuses ("Required attribute 'defaultDataProcessingRef' not
/// present!").
///
/// Recorded on every export, not only to an empty list: this tool did write the file, and an mzML
/// source's list states how THAT file was made (msconvert's own `Conversion to mzML`, a peak
/// picker). The step EXTENDS the source's default, as msconvert does when it re-writes an mzML:
/// the new entry holds the methods of the processing the source's spectra point at by default,
/// then this conversion one `order` later, and goes FIRST, so the writer makes it the default. Just
/// appending the step would leave it referenced by nothing, and would not keep the source's
/// default either: mzdata's writer ignores the default a source declares and names the first
/// entry, so through 0.16.0 an mzML's spectra silently moved to whatever processing came first
/// (`tiny.pwiz.1.1.mzML`: from `pwiz_processing` to `CompassXtract_x0020_processing`). The
/// source's entries stay in the list, after the step, for the elements that name one themselves;
/// `run.default_data_processing_id` goes on naming the source's default, because the writer uses
/// it only to leave out a `binaryDataArray`'s `dataProcessingRef` equal to it, and such an array
/// then inherits the new default, which extends that very entry. Where the source states no
/// processing, the step is the only entry.
///
/// Current archives extend the source pipelines with the operations that were applied. Earlier
/// archives logged those operations as standalone entries beside the source's default. Carry
/// those operations into the export chain when the default does not already hold them. Each
/// invocation starts its own entry, in list order, and matching a step already present consumes
/// one occurrence, so a filter repeated with identical options is represented twice.
///
/// Ids must be unique in an mzML, and a source written by this tool already holds
/// `mzpeak-convert` (another version, maybe) and this very step, so an id in use gets a numeric
/// suffix ([`free_id`]); the same version's software entry is reused ([`own_software`]).
fn add_mzml_conversion_step(target: &mut impl MSDataFileMetadata) {
    let mut taken = software_and_processing_ids(target);
    let software = own_software(target, &mut taken);
    // The source's default: the entry its run names (an mzML source's `defaultDataProcessingRef`,
    // as mzdata's reader hands it over), else, when it names none or one not in the list, the first.
    let named = target.run_description().and_then(|r| r.default_data_processing_id.clone());
    let source_default = named
        .as_deref()
        .and_then(|id| target.data_processings().iter().find(|dp| dp.id == id))
        .or_else(|| target.data_processings().first())
        .cloned();
    let mut methods = source_default.as_ref().map(|dp| dp.methods.clone()).unwrap_or_default();
    let next_order = |methods: &[ProcessingMethod]| methods.iter().map(|m| m.order).max().map_or(1, |o| o.saturating_add(1));
    let archive_steps = target
        .data_processings()
        .iter()
        .filter(|dp| is_numbered_id(&dp.id, CONVERSION_PROCESSING_ID) || is_numbered_id(&dp.id, filter::PROCESSING_ID))
        .filter(|dp| source_default.as_ref().is_none_or(|default| default.id != dp.id));
    // A step the default's chain already holds is that very method, once: each method of the
    // default answers for ONE step, so a step repeated with the same options (a second filter over
    // the same window) is in the chain as often as it ran.
    let mut unclaimed: Vec<bool> = vec![true; methods.len()];
    // A converter-owned entry records the invocation that created it as its first step. A
    // later rewrite may have extended that entry when it is the history of a derived entity.
    for method in archive_steps.filter_map(|dp| dp.methods.first()) {
        let held = (0..unclaimed.len())
            .find(|&at| unclaimed[at] && methods[at].software_reference == method.software_reference && methods[at].params == method.params);
        match held {
            Some(at) => unclaimed[at] = false,
            None => {
                let order = next_order(&methods);
                methods.push(ProcessingMethod { order, ..method.clone() });
            }
        }
    }
    let order = next_order(&methods);
    methods.push(ProcessingMethod {
        order,
        software_reference: software,
        // cvParams before userParams: the schema's order inside a processingMethod.
        params: vec![
            Param::builder().name("Conversion to mzML").curie(curie!(MS:1000544)).build(),
            conversion_options_param(),
        ],
    });
    let id = free_id("mzpeak_convert_to_mzml", &mut taken);
    target.data_processings_mut().insert(0, DataProcessing { id, methods });
    if let (Some(dp), Some(run)) = (source_default, target.run_description_mut()) {
        run.default_data_processing_id = Some(dp.id);
    }
}

/// A TDF spectrum from mzdata's reader on its way into an mzML, as the `--to mzml` lane sends each
/// one: [`bruker_native::TdfMobilityRemap`] puts the `ion mobility lower/upper limit` pair in order
/// and, with it the scan and selected-ion 1/K0, on the model its mobility array uses, evaluated as
/// mzdata evaluates the array (so a window's limits bracket its own peaks exactly), and adds the
/// window's MZP:1000006/7 band to the selected ion; [`demote_mzp_params`] then makes that band a
/// `userParam`, as mzML has no home for a non-PSI accession, and puts each list's `cvParam`s first.
fn tdf_mzml_description(remap: &bruker_native::TdfMobilityRemap, descr: &mut mzdata::spectrum::SpectrumDescription) {
    remap.apply(descr);
    demote_mzp_params(descr);
}

/// List the converter-owned MZP vocabulary in the archive's `cv_list`. Every timsTOF lane attaches
/// the isolation window's 1/K0 band as MZP:1000006/7 (`bruker_native::add_isolation_mobility_band`),
/// and an accession whose prefix is not in `cv_list` is unresolvable to a reader; the vendored
/// writer seeds only MS+UO. Idempotent.
fn ensure_mzp_cv(writer: &mut MzPeakWriterType<fs::File>) {
    mzpeak_prototyping::param::ensure_mzp_cv_entry(writer.controlled_vocabularies_mut());
}

/// Strip the CV binding from every converter-owned MZP param in a spectrum so it exports as an mzML
/// `userParam` (name + value + unit, no accession). mzdata's mzML writer stringifies a controlled
/// param's CURIE through `Display`, which panics on the `Unknown` CV this crate uses for MZP terms
/// (`mzdata-param-0.66.6/src/curie_.rs:99`); mzML has no legal home for a non-PSI accession anyway.
fn demote_mzp_params(descr: &mut mzdata::spectrum::SpectrumDescription) {
    demote_mzp_in(&mut descr.params);
    if let Some(ps) = descr.acquisition.params.as_mut() {
        demote_mzp_in(ps);
    }
    for scan in descr.acquisition.scans.iter_mut() {
        if let Some(ps) = scan.params.as_mut() {
            demote_mzp_in(ps);
        }
    }
    for prec in descr.precursor.iter_mut() {
        demote_mzp_in_precursor(prec);
    }
}

/// Drop the archive's integer grid axis (`tof_index` / `tof`, or the nameless non-standard array
/// the point reader hands back for it) from a spectrum that already carries the m/z reconstructed
/// from it. The vendored reader rebuilds `m/z array` from the axis but leaves the axis in the map
/// (a Centroid spectrum collapses to a peak list and loses it; a Profile spectrum keeps its raw
/// arrays), so the mzML export of every profile-facet grid archive — Shimadzu `.lcd` since 0.9.3,
/// all TOF-grid lanes since 0.10.1 — wrote a THIRD `binaryDataArray` per spectrum: 32-bit integers
/// under `MS:1000786 non-standard data array` with no name, which a re-import then stored as a
/// nameless column. mzML has m/z and intensity; the axis is the archive's business. Kept when no
/// m/z array exists (reconstruction failed): then the raw axis is the only evidence of the defect.
fn strip_grid_axis(arrays: &mut BinaryArrayMap) {
    if !arrays.has_array(&ArrayType::MZArray) {
        return;
    }
    arrays.byte_buffer_map.retain(|k, _| match k {
        ArrayType::NonStandardDataArray { name } => {
            let n: &str = name;
            !matches!(n, "tof_index" | "tof" | "")
        }
        _ => true,
    });
}

/// What the vendored reader states wrongly for an archive's spectrum, put right on the way into an
/// mzML (`filter_mzpeak_to_mzml`); the `.d → mzML` lane states each of them right. Through 0.16.0:
///
/// * PSI-MS names MS:1002815 `inverse reduced ion mobility`; the reader names every 1/K0 it rebuilds
///   from a scan's or a selected ion's `ion_mobility_value` column `inverse reduced ion mobility
///   drift time`, a label no PSI-MS release has (every selected ion of a timsTOF archive's export).
/// * The writer keeps a scan's 1/K0 in the scan's `ion_mobility_value` column AND in its
///   `parameters`, and the reader adds the column's copy after the list's: every MS2 `<scan>` of a
///   `--no-ims-compact` archive's export stated MS:1002815 twice (15,977 of PXD059079 2485's). A
///   scan keeps one of each accession with a given value and unit.
/// * The reader hands `spectra_metadata.time` back as a SPECTRUM-level `scan start time`, beside the
///   scan's own: mzML states the time on the scan. It is dropped, or becomes the scan's time where the
///   scan has none (an archive without its scans facet), in minutes, the scan's unit: the param's
///   own unit says what its value is in (minutes when it states none, as this writer maps the column).
fn correct_reader_terms(descr: &mut mzdata::spectrum::SpectrumDescription) {
    let time = descr.params.iter().find(|p| p.curie() == Some(curie!(MS:1000016))).map(|p| {
        p.value.to_f64().map(|t| match p.unit {
            Unit::Second => t / 60.0,
            Unit::Millisecond => t / 60_000.0,
            _ => t,
        })
    });
    if let Some(time) = time {
        descr.params.retain(|p| p.curie() != Some(curie!(MS:1000016)));
        // Without a scans facet the reader hands over one default scan, at time 0.
        match (descr.acquisition.scans.first_mut(), time) {
            (None, Ok(t)) => {
                let mut scan = mzdata::spectrum::ScanEvent::default();
                scan.start_time = t;
                descr.acquisition.scans.push(scan);
            }
            (Some(scan), Ok(t)) if scan.start_time == 0.0 => scan.start_time = t,
            _ => {}
        }
    }
    for scan in descr.acquisition.scans.iter_mut() {
        if let Some(ps) = scan.params.as_mut() {
            correct_reader_params(ps);
        }
    }
    for prec in descr.precursor.iter_mut() {
        correct_reader_ion_terms(prec);
    }
}

/// [`correct_reader_terms`] for a precursor's selected ions (a spectrum's or a chromatogram's).
fn correct_reader_ion_terms(prec: &mut mzdata::spectrum::Precursor) {
    for ion in prec.ions.iter_mut() {
        if let Some(ps) = ion.params.as_mut() {
            correct_reader_params(ps);
        }
    }
}

/// One parameter list of [`correct_reader_terms`]: MS:1002815 under its PSI-MS name, and one of each
/// controlled term with a given value and unit.
fn correct_reader_params(params: &mut Vec<Param>) {
    for p in params.iter_mut() {
        if p.curie() == Some(curie!(MS:1002815)) {
            p.name = "inverse reduced ion mobility".to_string();
        }
    }
    let mut seen: Vec<(mzdata::params::CURIE, mzdata::params::Value, Unit)> = Vec::new();
    params.retain(|p| match p.curie() {
        Some(c) if seen.iter().any(|(sc, sv, su)| *sc == c && *sv == p.value && *su == p.unit) => false,
        Some(c) => {
            seen.push((c, p.value.clone(), p.unit));
            true
        }
        None => true,
    });
}

/// [`demote_mzp_params`] for a chromatogram.
fn demote_mzp_params_chrom(descr: &mut ChromatogramDescription) {
    demote_mzp_in(&mut descr.params);
    for prec in descr.precursor.iter_mut() {
        demote_mzp_in_precursor(prec);
    }
}

fn demote_mzp_in_precursor(prec: &mut mzdata::spectrum::Precursor) {
    demote_mzp_in(&mut prec.activation.params);
    for ion in prec.ions.iter_mut() {
        if let Some(ps) = ion.params.as_mut() {
            demote_mzp_in(ps);
        }
    }
}

/// Also puts the list's `cvParam`s before its `userParam`s (a stable sort: each kind keeps its own
/// order), as mzML's `ParamGroup` requires: mzdata writes a list in the order it holds it, a demoted
/// MZP term can sit before a PSI one, and mzdata's TDF reader gives every diaPASEF scan its
/// `window group` userParam before its MS:1002815 cvParam — one XSD error per MS2 `<scan>` of a
/// timsTOF export through 0.16.0.
fn demote_mzp_in(params: &mut [Param]) {
    for p in params.iter_mut() {
        if p.controlled_vocabulary == Some(ControlledVocabulary::Unknown) {
            p.controlled_vocabulary = None;
            p.accession = None;
        }
    }
    params.sort_by_key(|p| !p.is_controlled());
}

/// The id of the `data_processing_method_list` entry an archive lane records its conversion under
/// ([`add_processing_metadata`]); its method is the one [`mirror_transformations`] extends.
const CONVERSION_PROCESSING_ID: &str = "mzpeak_convert_conversion";

/// Record this conversion in an archive: software `mzpeak-convert` of this version and a
/// processing entry [`CONVERSION_PROCESSING_ID`] whose one method names it and states the command
/// line and MS:1000530 `file format conversion`. A source this tool wrote brings both ids with it —
/// an mzML export holds the software entry, an export of an archive that archive's conversion — and
/// through 0.17.0-rc.1 they were pushed a second time under the same ids (`BSA-FT-HCD.mzML`
/// exported and converted back: two `mzpeak-convert` 0.17.0-rc.1 entries). The same version's
/// software entry is reused, another version's keeps its id and this one gets the next
/// ([`own_software`]), and the entry's id is the first free one (`mzpeak_convert_conversion_2`).
///
/// The term is stated here, last: the vendored writer adds it only to a method that states no data
/// transformation, and this method gains one (MS:1003901) whenever the conversion trims zeros
/// ([`mirror_transformations`]) — an archive that declared a zero trim no longer said its own step
/// is a format conversion, while one without a trim did.
fn add_processing_metadata(writer: &mut MzPeakWriterType<fs::File>) {
    let mut taken = software_and_processing_ids(writer);
    let software = own_software(writer, &mut taken);
    writer.data_processings_mut().push(DataProcessing {
        id: free_id(CONVERSION_PROCESSING_ID, &mut taken),
        methods: vec![ProcessingMethod {
            order: 1,
            software_reference: software,
            params: vec![conversion_options_param(), Param::builder().name("file format conversion").curie(FILE_FORMAT_CONVERSION).build()],
        }],
    });
}

/// Keep each source processing scope on its own complete pipeline. The standalone conversion
/// remains available for derived entities whose source has no processing description.
fn extend_archive_processing_pipelines(target: &mut impl MSDataFileMetadata) {
    let processings = target.data_processings_mut();
    let Some((conversion, source)) = processings.split_last_mut() else { return };
    if !is_numbered_id(&conversion.id, CONVERSION_PROCESSING_ID) {
        return;
    }
    let Some(step) = conversion.methods.first() else { return };
    for pipeline in source {
        let order = pipeline.methods.iter().map(|method| method.order).max().map_or(1, |order| order.saturating_add(1));
        pipeline.methods.push(ProcessingMethod { order, ..step.clone() });
    }
}

/// MS:1000530 `file format conversion`, the term of this conversion's own processing method.
const FILE_FORMAT_CONVERSION: mzdata::params::CURIE = curie!(MS:1000530);

/// The `transformations` entries that are PSI-MS's MS:1003901 `zero intensity point trimming`
/// ("remove excess zero intensity value data points from a spectrum"): the writer's zero-run mask,
/// which keeps the zeros flanking signal as the term's definition describes, the Shimadzu profile
/// route's scan-window pad trim, and the Agilent profile grid reader's dropped zero samples.
const ZERO_INTENSITY_TRIMMING: [&str; 3] = ["zero-run-mask", "shimadzu:span-trim", "agilent:drop-zero-samples"];

/// Mirror the `transformations` index block into this conversion's own processing method, so a
/// reader of `data_processing_method_list` alone learns what the conversion applied (review
/// 2026-09-30 §E; the block itself is decision D15's). Each entry becomes a `transformation`
/// userParam carrying the entry verbatim, `tof-grid:5ppm` included; PSI-MS has a term for one kind
/// only, MS:1003901, added once, first, when any [`ZERO_INTENSITY_TRIMMING`] entry is present — a
/// child of MS:1000452 `data transformation`, which is where the spec's CvMapping puts a method's
/// terms. No other entry has an exact term (a re-sort, a codec, a unit or a grid is not a data
/// transformation PSI-MS names), and a userParam leaves the CvMapping rules untouched. An archive
/// with no entry keeps the method as it was. Run on the writer before `finish_parquet`, which copies
/// the list into the index and every metadata footer.
fn mirror_transformations(target: &mut impl MSDataFileMetadata, applied: &[&str]) {
    // This conversion's entry is the last of its id ([`add_processing_metadata`] pushes it, under
    // the next free number when the source brought one), and its one method is this tool's.
    let Some(method) = target
        .data_processings_mut()
        .iter_mut()
        .rev()
        .find(|dp| is_numbered_id(&dp.id, CONVERSION_PROCESSING_ID))
        .and_then(|dp| dp.methods.iter_mut().find(|m| is_numbered_id(&m.software_reference, OWN_SOFTWARE_ID)))
    else {
        return;
    };
    if applied.iter().any(|t| ZERO_INTENSITY_TRIMMING.contains(t)) {
        method.params.insert(0, Param::builder().name("zero intensity point trimming").curie(curie!(MS:1003901)).build());
    }
    // The vendor's centroid lists are its peak picking, stored by this conversion.
    if applied.iter().any(|t| [thermo_centroids::VENDOR_CENTROIDS, thermo_centroids::VENDOR_CENTROIDS_ONLY].contains(t)) {
        method.params.insert(0, Param::builder().name("peak picking").curie(curie!(MS:1000035)).build());
    }
    // Before the method's `file format conversion`, which stays last (the order every release wrote).
    let at = method.params.iter().position(|p| p.curie() == Some(FILE_FORMAT_CONVERSION)).unwrap_or(method.params.len());
    method.params.splice(
        at..at,
        applied.iter().map(|t| Param::new_key_value("transformation", mzdata::params::Value::String(t.to_string()))),
    );
}

/// The `conversion options` param every conversion records (the archive lanes'
/// [`add_processing_metadata`], the mzML lanes' [`add_mzml_conversion_step`]): this command line.
fn conversion_options_param() -> Param {
    // `args_os`, not `args`: `std::env::args` panics on an argument that is not valid Unicode (a
    // Latin-1 file name on Linux), which aborted every archive conversion of such a file through
    // 0.16.0 — and, once the mzML lanes record their step too, every mzML export of one.
    Param::new_key_value("conversion options", conversion_options(std::env::args_os().skip(1)))
}

/// The command line (`args`, without the program name) as [`conversion_options_param`] records it:
/// provenance without leaking the operator's filesystem. Flags are kept verbatim, but any
/// path-shaped argument is reduced to its last component — for `--flag=path`, the value only, so
/// the option's name stays. The raw command line would otherwise embed absolute input/output
/// paths — home directory, scratch dirs — in every distributed file. `/` counts as a separator
/// everywhere, as Windows takes `C:/Users/…/run.wiff` as readily as `C:\Users\…\run.wiff`, which
/// once kept its full path because only the platform's own separator was looked for.
fn conversion_options(args: impl IntoIterator<Item = std::ffi::OsString>) -> String {
    fn last_component(a: &str) -> String {
        if !(a.contains('/') || a.contains(std::path::MAIN_SEPARATOR)) {
            return a.to_string();
        }
        // `components`, not `file_name`: a path ending in `..` has no file name, and the whole
        // path must not come back in its place.
        Path::new(a)
            .components()
            .next_back()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    args.into_iter()
        .map(|a| {
            let a = a.to_string_lossy();
            match a.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => format!("{flag}={}", last_component(value)),
                _ => last_component(&a),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

fn reader_format<R: std::io::Read + std::io::Seek>(reader: &MZReaderType<R>) -> &'static str {
    match reader {
        MZReaderType::MzML(_) => "mzML",
        MZReaderType::IMzML(_) => "imzML",
        MZReaderType::BrukerTDF(_) => "Bruker TDF (.d)",
        MZReaderType::ThermoRaw(_) => "Thermo .raw",
        _ => "other",
    }
}


#[cfg(test)]
#[path = "../tests/common/corpus.rs"]
mod corpus_gate;

#[cfg(test)]
#[path = "../tests/common/mzml_meta.rs"]
mod mzml_meta;

#[cfg(test)]
mod tests {
    use super::expand_empty_param_groups;
    use super::{decode_single_byte, rewrite_encoding_decl_to_utf8, sniff_xml_encoding};
    use super::{require_aligned_arrays, tof_grid, tof_grid_spectrum, TofRoute};
    use mzdata::params::Param;
    use mzdata::prelude::*;
    use mzdata::spectrum::bindata::{ArrayType, BinaryDataArrayType, DataArray};
    use mzdata::spectrum::{BinaryArrayMap, MultiLayerSpectrum, SpectrumDescription};
    use mzpeaks::{CentroidPeak, DeconvolutedPeak};

    /// `dir/run.d` holding only a HyStar `chromatography-data.sqlite`, one chunk per trace:
    /// (Id, Description, Type, Unit, seconds, values).
    fn hystar_dot_d(dir: &std::path::Path, traces: &[(i64, &str, i64, i64, &[f64], &[f32])]) -> std::path::PathBuf {
        let dot_d = dir.join("run.d");
        std::fs::create_dir_all(&dot_d).unwrap();
        let c = rusqlite::Connection::open(dot_d.join("chromatography-data.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE TraceSources (Id INTEGER PRIMARY KEY,Description TEXT,Instrument TEXT,InstrumentId TEXT,Type INTEGER,Unit INTEGER,TimeOffset REAL,Color INTEGER);
             CREATE TABLE TraceChunks (Trace INTEGER NOT NULL,Times BLOB NOT NULL,Intensities BLOB NOT NULL);",
        )
        .unwrap();
        for (id, description, kind, unit, seconds, values) in traces {
            c.execute(
                "INSERT INTO TraceSources (Id, Description, Instrument, Type, Unit, TimeOffset) VALUES (?1, ?2, 'Agilent ICF System', ?3, ?4, 0.0)",
                rusqlite::params![id, description, kind, unit],
            )
            .unwrap();
            let t: Vec<u8> = seconds.iter().flat_map(|x| x.to_le_bytes()).collect();
            let v: Vec<u8> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
            c.execute("INSERT INTO TraceChunks VALUES (?1, ?2, ?3)", rusqlite::params![id, t, v]).unwrap();
        }
        dot_d
    }

    /// `dot_d` through `finish_chromatograms` into `archive`, beside the TIC/BPC synthesized from one
    /// MS1 spectrum at 2.5 min; returns the transformations entries it declared.
    fn write_trace_archive(dot_d: &std::path::Path, archive: &std::path::Path) -> Vec<String> {
        let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
            .chromatogram_chunked_encoding(None)
            .build(std::fs::File::create(archive).unwrap(), true);
        let _ = super::fixup_run_metadata(&mut writer, dot_d);
        let ms1 = super::Ms1Chroms { time: vec![2.5], tic: vec![10.0], bpc: vec![4.0], saw_ms1: true, ..Default::default() };
        let applied = super::finish_chromatograms(&mut writer, dot_d, &ms1, std::iter::empty(), true).unwrap();
        writer.finish_parquet().unwrap().finish().unwrap();
        applied
    }

    /// A fresh `mzpc-device-traces-<tag>-<pid>` directory and the guard that removes it.
    fn trace_scratch(tag: &str) -> (std::path::PathBuf, RmDir) {
        let dir = std::env::temp_dir().join(format!("mzpc-device-traces-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), RmDir(dir))
    }

    /// Every Bruker lane ends in `finish_chromatograms`, so this is where a `.d`'s HyStar device
    /// traces join the facet: HyStar's own MS trace kept as the run's TIC (so only the base-peak
    /// chromatogram is synthesized, ahead of it), a bar trace stated in pascal (64-bit, dividing back
    /// to the stored bar exactly) with its type also a parameter and the rescale declared, its times
    /// HyStar's seconds stored in minutes and that declared too — and the input directory left
    /// exactly as it was.
    #[test]
    fn finish_chromatograms_writes_the_bruker_device_traces() {
        use mzdata::params::Unit;
        use mzdata::spectrum::ChromatogramType;
        use mzpeak_prototyping::MzPeakReader;

        let (dir, _cleanup) = trace_scratch("finish");
        let dot_d = hystar_dot_d(
            &dir,
            &[(1, "TIC,±MS", 1, 6, &[2.0, 3.0], &[180.0, 170.02]), (2, "Pump HP:Pressure - [bar]", 9999, 3, &[2.0, 3.0], &[180.0, 170.02])],
        );
        let listing = || {
            let mut entries: Vec<_> = std::fs::read_dir(&dot_d)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    let m = e.metadata().unwrap();
                    (e.file_name(), m.len(), m.modified().unwrap())
                })
                .collect();
            entries.sort();
            entries
        };
        let before = listing();

        let path = dir.join("run.mzpeak");
        let applied = write_trace_archive(&dot_d, &path);
        assert_eq!(listing(), before, "reading the device traces changed the input directory");
        assert_eq!(applied, ["chromatogram-time-to-minutes", "bruker:trace-unit-rescale"]);

        let mut r = MzPeakReader::new(&path).unwrap();
        let chroms: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
        assert_eq!(chroms.iter().map(|c| c.id()).collect::<Vec<_>>(), ["BPC", "TIC,±MS", "Pump HP:Pressure - [bar]"]);
        let hystar_tic = &chroms[1];
        assert_eq!(hystar_tic.chromatogram_type(), ChromatogramType::TotalIonCurrentChromatogram);
        assert_eq!(
            hystar_tic.arrays.get(&ArrayType::IntensityArray).unwrap().to_f32().unwrap().to_vec(),
            [180.0, 170.02],
            "HyStar's trace is stored as it is, not replaced by a summed one"
        );
        let pressure = &chroms[2];
        assert_eq!(pressure.chromatogram_type(), ChromatogramType::PressureChromatogram);
        assert!(pressure.params().iter().any(|p| p.curie() == Some(mzdata::curie!(MS:1003019))), "the type is a parameter too");
        let p = pressure.arrays.get(&ArrayType::PressureArray).expect("a pressure array");
        assert_eq!((p.unit, p.dtype), (Unit::Pascal, BinaryDataArrayType::Float64));
        assert_eq!(p.to_f64().unwrap().iter().map(|pa| (pa / 1e5) as f32).collect::<Vec<_>>(), [180.0, 170.02]);
        let t = pressure.arrays.get(&ArrayType::TimeArray).unwrap();
        assert_eq!(t.to_f64().unwrap().to_vec(), vec![2.0 / 60.0, 3.0 / 60.0]);
    }

    /// What a source carries is stored, and the MS1-summed TIC and base-peak chromatograms are added
    /// only for the kind it lacks: a LabSolutions export's per-event pairs (`TIC1`/`BPC1`, …) all stay
    /// and nothing is synthesized beside them; a source with a TIC alone gains the base-peak
    /// chromatogram, ahead of it; a source without either gets both; `--no-chromatograms` synthesizes
    /// nothing and stores the source's either way.
    #[test]
    fn source_tic_and_base_peak_chromatograms_are_kept() {
        use mzdata::spectrum::ChromatogramType::{self, BasePeakChromatogram as Bpc, TotalIonCurrentChromatogram as Tic};
        use mzpeak_prototyping::MzPeakReader;

        let (dir, _cleanup) = trace_scratch("keep-source");
        let tic = |id: &str, v: &[f64]| {
            super::synth_chromatogram(id, Param::builder().name("total ion current chromatogram").curie(mzdata::curie!(MS:1000235)).build(), &[1.0, 2.0], v).unwrap()
        };
        let bpc = |id: &str, v: &[f64]| {
            super::synth_chromatogram(id, Param::builder().name("basepeak chromatogram").curie(mzdata::curie!(MS:1000628)).build(), &[1.0, 2.0], v).unwrap()
        };
        let ms1 = super::Ms1Chroms { time: vec![2.5], tic: vec![10.0], bpc: vec![4.0], saw_ms1: true, ..Default::default() };
        let written = |name: &str, source: Vec<super::Chromatogram>, synth: bool| -> Vec<(String, ChromatogramType, Vec<f32>)> {
            let path = dir.join(format!("{name}.mzpeak"));
            let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
                .chromatogram_chunked_encoding(None)
                .build(std::fs::File::create(&path).unwrap(), true);
            let _ = super::fixup_run_metadata(&mut writer, &dir);
            super::finish_chromatograms(&mut writer, &dir, &ms1, source.into_iter(), synth).unwrap();
            writer.finish_parquet().unwrap().finish().unwrap();
            let mut r = MzPeakReader::new(&path).unwrap();
            (0..r.len_chromatograms())
                .map(|i| {
                    let c = r.get_chromatogram(i).unwrap();
                    let intensity = c.arrays.get(&ArrayType::IntensityArray).unwrap().to_f32().unwrap().to_vec();
                    (c.id().to_string(), c.chromatogram_type(), intensity)
                })
                .collect()
        };
        let pairs = || vec![tic("TIC1", &[5.0, 6.0]), bpc("BPC1", &[1.0, 2.0]), tic("TIC2", &[7.0, 8.0]), bpc("BPC2", &[3.0, 4.0])];
        let row = |id: &str, kind: ChromatogramType, v: &[f32]| (id.to_string(), kind, v.to_vec());
        assert_eq!(
            written("pairs", pairs(), true),
            [row("TIC1", Tic, &[5.0, 6.0]), row("BPC1", Bpc, &[1.0, 2.0]), row("TIC2", Tic, &[7.0, 8.0]), row("BPC2", Bpc, &[3.0, 4.0])],
            "every per-event pair is stored and none is synthesized beside them"
        );
        assert_eq!(
            written("tic-only", vec![tic("TIC1", &[5.0, 6.0])], true),
            [row("BPC", Bpc, &[4.0]), row("TIC1", Tic, &[5.0, 6.0])],
            "only the kind the source lacks is synthesized, ahead of the source's"
        );
        assert_eq!(
            written("none", Vec::new(), true),
            [row("TIC", Tic, &[10.0]), row("BPC", Bpc, &[4.0])],
            "a source without them gets both"
        );
        assert_eq!(written("off", pairs(), false).len(), 4, "--no-chromatograms stores the source's and synthesizes nothing");
    }

    /// A vendor chromatogram is built with the vendor's id, type term and seconds, and the facet
    /// stores it in minutes with the conversion declared — the Shimadzu per-event pair, here the
    /// first values LabSolutions exports for Blind_P1_pos_012's `TIC1`.
    #[test]
    fn a_vendor_chromatogram_keeps_its_id_and_type_and_lands_in_minutes() {
        use mzdata::params::Unit;
        use mzdata::spectrum::ChromatogramType;
        use mzpeak_prototyping::MzPeakReader;

        let tic = super::source_chromatogram("TIC1", ChromatogramType::TotalIonCurrentChromatogram, &[0.0, 0.1, 0.2], &[12877.0, 13109.0, 12673.0]).unwrap();
        assert_eq!(tic.id(), "TIC1");
        assert_eq!(tic.arrays.get(&ArrayType::TimeArray).unwrap().unit, Unit::Second);
        assert!(tic.params().iter().any(|p| p.curie() == Some(mzdata::curie!(MS:1000235))), "the type term is a parameter too");

        let (dir, _cleanup) = trace_scratch("vendor-chromatogram");
        let path = dir.join("run.mzpeak");
        let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
            .chromatogram_chunked_encoding(None)
            .build(std::fs::File::create(&path).unwrap(), true);
        let _ = super::fixup_run_metadata(&mut writer, &dir);
        let ms1 = super::Ms1Chroms { time: vec![2.5], tic: vec![10.0], bpc: vec![4.0], saw_ms1: true, ..Default::default() };
        let applied = super::finish_chromatograms(&mut writer, &dir, &ms1, std::iter::once(tic), true).unwrap();
        writer.finish_parquet().unwrap().finish().unwrap();
        assert_eq!(applied, ["chromatogram-time-to-minutes"], "seconds were stored as minutes, and said so");
        let mut r = MzPeakReader::new(&path).unwrap();
        let chroms: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
        assert_eq!(chroms.iter().map(|c| c.id()).collect::<Vec<_>>(), ["BPC", "TIC1"], "the vendor's TIC stays; only the base-peak trace is summed");
        let t = chroms[1].arrays.get(&ArrayType::TimeArray).unwrap();
        assert_eq!((t.unit, t.to_f64().unwrap().to_vec()), (Unit::Minute, vec![0.0, 0.1 / 60.0, 0.2 / 60.0]));
        assert_eq!(chroms[1].arrays.get(&ArrayType::IntensityArray).unwrap().to_f32().unwrap().to_vec(), [12877.0, 13109.0, 12673.0]);
    }

    /// What `chromatogram_time_to_minutes` does to the time units a source states. Seconds and
    /// milliseconds become 64-bit minutes, a 32-bit source included: the rescale it replaced wrote
    /// the quotient back into the array's own Float32 (1 s as 0.016666668 min). Minutes, an array that
    /// states no unit, and seconds that are all zero change no stored value, so nothing is declared.
    #[test]
    fn chromatogram_times_are_stored_as_64_bit_minutes() {
        use mzdata::params::Unit;

        let times = |dtype: BinaryDataArrayType, unit: Unit, values: &[f64]| {
            let mut t = DataArray::wrap(&ArrayType::TimeArray, dtype, Vec::new());
            match dtype {
                BinaryDataArrayType::Float32 => t.update_buffer(&values.iter().map(|&v| v as f32).collect::<Vec<_>>()).unwrap(),
                _ => t.update_buffer(values).unwrap(),
            };
            t.unit = unit;
            let mut arrays = BinaryArrayMap::new();
            arrays.add(t);
            arrays
        };
        let stored = |arrays: &BinaryArrayMap| {
            let t = arrays.get(&ArrayType::TimeArray).unwrap();
            (t.unit, t.dtype, t.to_f64().unwrap().to_vec())
        };

        let mut seconds = times(BinaryDataArrayType::Float32, Unit::Second, &[0.0, 1.0, 90.0]);
        assert!(super::chromatogram_time_to_minutes(&mut seconds).unwrap());
        assert_eq!(stored(&seconds), (Unit::Minute, BinaryDataArrayType::Float64, vec![0.0, 1.0 / 60.0, 1.5]));
        let mut milliseconds = times(BinaryDataArrayType::Float64, Unit::Millisecond, &[30_000.0]);
        assert!(super::chromatogram_time_to_minutes(&mut milliseconds).unwrap());
        assert_eq!(stored(&milliseconds), (Unit::Minute, BinaryDataArrayType::Float64, vec![0.5]));
        for (unit, values) in [(Unit::Minute, vec![1.0]), (Unit::Unknown, vec![90.0]), (Unit::Second, vec![0.0])] {
            let mut same = times(BinaryDataArrayType::Float64, unit, &values);
            assert!(!super::chromatogram_time_to_minutes(&mut same).unwrap(), "{unit:?}");
            assert_eq!(stored(&same).2, values, "{unit:?}");
        }
    }

    /// An mzML-lane archive built by 0.11.5 or earlier declares its chromatogram times in seconds
    /// (`UO:0000010`), ProteoWizard's unit. `--rt` is in minutes and converts its window into the
    /// declared unit, so it cuts such an archive where it says. The converter no longer writes a
    /// seconds column, so this one is built with the writer.
    #[test]
    fn an_rt_window_reads_a_seconds_column_in_its_unit() {
        use mzdata::params::Unit;
        use mzdata::spectrum::ChromatogramDescription;
        use mzpeak_prototyping::writer::AbstractMzPeakWriter;
        use mzpeak_prototyping::MzPeakReader;

        let (dir, _cleanup) = trace_scratch("seconds-column");
        let sic = {
            let mut time = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, Vec::new());
            time.update_buffer(&[0.0f64, 1.0, 2.0, 3.0, 4.0, 60.0]).unwrap();
            time.unit = Unit::Second;
            let mut intensity = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
            intensity.update_buffer(&[1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();
            let mut arrays = BinaryArrayMap::new();
            arrays.add(time);
            arrays.add(intensity);
            super::Chromatogram::new(ChromatogramDescription { id: "sic".to_string(), ..Default::default() }, arrays)
        };
        let src = dir.join("seconds.mzpeak");
        let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
            .chromatogram_chunked_encoding(None)
            .sample_array_types_from_chromatograms(std::iter::once(sic.clone()))
            .build(std::fs::File::create(&src).unwrap(), true);
        let _ = super::fixup_run_metadata(&mut writer, &dir);
        writer.write_chromatogram(&sic).unwrap();
        writer.finish_parquet().unwrap().finish().unwrap();
        let declared = |archive: &std::path::Path| {
            let mut r = MzPeakReader::new(archive).unwrap();
            let c = r.get_chromatogram(0).unwrap();
            let t = c.arrays.get(&ArrayType::TimeArray).unwrap();
            (t.unit, t.to_f64().unwrap().to_vec())
        };
        assert_eq!(declared(&src).0, Unit::Second, "the archive under test has a seconds column");

        let out = dir.join("rt.mzpeak");
        super::filter::run(&src, &out, &super::filter::FilterOpts { rt: Some((0.0, 0.05)), ..Default::default() }).unwrap();
        assert_eq!(declared(&out), (Unit::Second, vec![0.0, 1.0, 2.0, 3.0]), "0.05 min is 3 s");
    }

    /// `--rt` on an archive holding device traces. Their values sit in each chromatogram's auxiliary
    /// arrays, outside the data facet, and the window used to cut only the time rows: a filtered
    /// trace paired 3 times with 6 values, and an mzML export of it wrote value arrays longer than
    /// `defaultArrayLength`. The values are cut with their times.
    #[test]
    fn an_rt_window_cuts_the_device_trace_values_with_their_times() {
        use mzpeak_prototyping::MzPeakReader;

        let (dir, _cleanup) = trace_scratch("rt");
        let seconds = [60.0, 120.0, 180.0, 240.0, 300.0, 360.0];
        let dot_d = hystar_dot_d(
            &dir,
            &[
                (1, "Pump HP:Pressure - [bar]", 9999, 3, &seconds, &[100.0, 110.0, 120.0, 130.0, 140.0, 150.0]),
                (2, "Fraction A - [%]", 5, 4, &seconds, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
            ],
        );
        let src = dir.join("run.mzpeak");
        write_trace_archive(&dot_d, &src);
        let out = dir.join("rt.mzpeak");
        super::filter::run(&src, &out, &super::filter::FilterOpts { rt: Some((2.0, 4.0)), ..Default::default() }).unwrap();

        let mut r = MzPeakReader::new(&out).unwrap();
        let chroms: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
        let trace = |id: &str| chroms.iter().find(|c| c.id() == id).unwrap_or_else(|| panic!("no {id}"));
        let values = |id: &str, array: ArrayType| {
            let c = trace(id);
            (c.arrays.get(&ArrayType::TimeArray).unwrap().to_f64().unwrap().to_vec(), c.arrays.get(&array).unwrap().to_f64().unwrap().to_vec())
        };
        assert_eq!(values("Pump HP:Pressure - [bar]", ArrayType::PressureArray), (vec![2.0, 3.0, 4.0], vec![110.0e5, 120.0e5, 130.0e5]));
        assert_eq!(
            values("Fraction A - [%]", ArrayType::nonstandard("Fraction A - [%]")),
            (vec![2.0, 3.0, 4.0], vec![2.0, 3.0, 4.0])
        );
    }

    /// Each wavelength spectrum goes before the first mass spectrum it precedes in time, and neither
    /// facet is sorted: a native SciEX archive's mass spectra are not in time order.
    #[test]
    fn interleaving_keeps_each_facets_own_order() {
        use super::ExportItem::{Mass, Wavelength};
        let mass = [(0, Some(5.0)), (1, Some(1.0)), (2, Some(6.0))];
        let uv = [(0, Some(0.5)), (1, Some(5.5)), (2, None), (3, Some(9.0))];
        assert_eq!(
            super::interleave_by_time(&mass, &uv),
            [Wavelength(0), Mass(0), Mass(1), Wavelength(1), Mass(2), Wavelength(3), Wavelength(2)]
        );
        assert_eq!(super::interleave_by_time(&[(0, Some(1.0))], &[(0, Some(1.0))]), [Mass(0), Wavelength(0)], "a tie goes to the mass spectrum");
        assert_eq!(super::interleave_by_time(&[(0, None)], &[(0, Some(1.0))]), [Mass(0), Wavelength(0)]);
        assert_eq!(
            super::interleave_by_time(&[(0, Some(1.0))], &[(0, Some(f64::NAN)), (1, Some(2.0)), (2, Some(0.5))]),
            [Wavelength(2), Mass(0), Wavelength(1), Wavelength(0)],
            "wavelength spectra by time, a NaN at the end"
        );
    }

    /// `x.mzpeak -o y.mzML --rt a-b` cuts the chromatograms to the window, as filtering into an
    /// archive and exporting that does. The direct export kept the spectra in the window and wrote
    /// every source chromatogram whole: on a TSF run's archive, TIC and BIC of 15 points beside all six
    /// HyStar traces uncut (352 points of pressure), where the two-step route wrote none of them.
    #[test]
    fn a_filtered_mzml_export_cuts_the_chromatograms_to_the_window() {
        let (dir, _cleanup) = trace_scratch("rt-mzml");
        let seconds = [60.0, 120.0, 180.0, 240.0, 300.0, 360.0];
        let dot_d = hystar_dot_d(
            &dir,
            &[
                (1, "Pump HP:Pressure - [bar]", 9999, 3, &seconds, &[100.0, 110.0, 120.0, 130.0, 140.0, 150.0]),
                (2, "Fraction A - [%]", 5, 4, &seconds, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
            ],
        );
        let src = dir.join("run.mzpeak");
        write_trace_archive(&dot_d, &src);
        let window = super::filter::FilterOpts { rt: Some((2.0, 4.0)), ..Default::default() };
        let direct = dir.join("direct.mzML");
        super::filter_mzpeak_to_mzml(&src, &direct, &window).unwrap();
        let filtered = dir.join("rt.mzpeak");
        super::filter::run(&src, &filtered, &window).unwrap();
        let two_step = dir.join("two-step.mzML");
        super::filter_mzpeak_to_mzml(&filtered, &two_step, &super::filter::FilterOpts::default()).unwrap();

        // Each trace's `defaultArrayLength`, and its time array's first and last value as written.
        let traces = |mzml: &std::path::Path| -> Vec<(String, usize)> {
            let xml = std::fs::read_to_string(mzml).unwrap();
            ["Pump HP:Pressure - [bar]", "Fraction A - [%]"]
                .iter()
                .map(|id| {
                    let start = xml.find(&format!("<chromatogram id=\"{id}\"")).unwrap_or_else(|| panic!("{}: no chromatogram {id}", mzml.display()));
                    let tag = &xml[start..start + xml[start..].find('>').unwrap()];
                    let len = tag.split("defaultArrayLength=\"").nth(1).and_then(|v| v.split('"').next()).unwrap().parse().unwrap();
                    (id.to_string(), len)
                })
                .collect()
        };
        assert_eq!(traces(&direct), traces(&two_step), "the direct and the two-step export disagree");
        assert_eq!(traces(&direct).iter().map(|t| t.1).collect::<Vec<_>>(), [3, 3], "2, 3 and 4 min are in the window");
    }

    /// The archive → mzML export of device traces: `<chromatogramList count>` is what is written
    /// (mzdata's writer said 2, its own TIC/BPC pair, however many source chromatograms followed),
    /// and each trace states its chromatogram type as a cvParam, the only place mzML has for it.
    #[test]
    fn the_mzml_export_counts_and_types_the_device_traces() {
        let (dir, _cleanup) = trace_scratch("mzml");
        let dot_d = hystar_dot_d(
            &dir,
            &[
                (1, "Pump HP:Pressure - [bar]", 9999, 3, &[120.0, 180.0], &[100.0, 110.0]),
                (2, "Fraction A - [%]", 5, 4, &[120.0, 180.0], &[1.0, 2.0]),
            ],
        );
        let src = dir.join("run.mzpeak");
        write_trace_archive(&dot_d, &src);
        let out = dir.join("run.mzML");
        super::filter_mzpeak_to_mzml(&src, &out, &super::filter::FilterOpts::default()).unwrap();

        let xml = std::fs::read_to_string(&out).unwrap();
        let written = xml.matches("<chromatogram ").count();
        assert_eq!(written, 4, "the writer's TIC and BPC, and the two traces");
        assert!(xml.contains(&format!("<chromatogramList count=\"{written}\"")), "a stale chromatogramList count");
        let element = |id: &str| {
            let start = xml.find(&format!("<chromatogram id=\"{id}\"")).unwrap_or_else(|| panic!("no chromatogram {id}"));
            &xml[start..start + xml[start..].find("</chromatogram>").unwrap()]
        };
        assert!(element("Pump HP:Pressure - [bar]").contains("accession=\"MS:1003019\""), "a pressure chromatogram");
        assert!(element("Fraction A - [%]").contains("accession=\"MS:1000625\""), "ProteoWizard's generic chromatogram");
    }

    /// `--to mzml` from a Bruker `.d`. The native TSF and BAF branches write through
    /// `write_native_mzml`, which wrote no chromatogram but the mzML writer's own TIC/BPC, so a TSF
    /// run converted straight to mzML had 2 chromatograms where its archive, and that archive's mzML
    /// export, have 8. The HyStar traces follow the spectra, HyStar's own MS trace kept as the TIC, so
    /// only the base-peak chromatogram is summed, over the MS1 spectra, as `BPC` — as in the archive.
    #[test]
    fn a_native_mzml_export_carries_the_bruker_device_traces() {
        let (dir, _cleanup) = trace_scratch("native-mzml");
        let dot_d = hystar_dot_d(
            &dir,
            &[
                (1, "TIC,±MS", 1, 6, &[60.0, 120.0], &[10.0, 20.0]),
                (2, "Pump HP:Pressure - [bar]", 9999, 3, &[60.0, 120.0], &[100.0, 110.0]),
                (3, "Fraction A - [%]", 5, 4, &[60.0, 120.0], &[1.0, 2.0]),
            ],
        );
        let out = dir.join("run.mzML");
        super::write_native_mzml(&dot_d, &out, 2, |i| {
            let mut spec = spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i);
            spec.description_mut().ms_level = 1;
            Ok(spec)
        })
        .unwrap();
        let xml = std::fs::read_to_string(&out).unwrap();
        let written = xml.matches("<chromatogram ").count();
        assert_eq!(written, 4, "HyStar's MS trace, the summed base-peak chromatogram and the two device traces");
        assert!(xml.contains(&format!("<chromatogramList count=\"{written}\"")), "a stale chromatogramList count");
        for id in ["TIC,±MS", "BPC", "Pump HP:Pressure - [bar]", "Fraction A - [%]"] {
            assert!(xml.contains(&format!("<chromatogram id=\"{id}\"")), "no chromatogram {id}");
        }
        assert!(!xml.contains("<chromatogram id=\"TIC\""), "HyStar's MS trace is the TIC; the writer adds none");
    }

    /// `--to mzml` from a native reader whose scans carry their pixel — the Waters imaging lane,
    /// whose reader runs on Windows only; what it hands the writer is built here. Such an export
    /// wrote `cvRef="IMS"` positions under a `<cvList>` of MS and UO, and no grid: the header sink
    /// was given no vocabulary on this lane. With the reader's grid the export declares `IMS`,
    /// states the grid in a `<scanSettingsList>`, and its index follows the longer header; without
    /// one (every other native export, and a Waters run whose laser positions fit no grid, which
    /// gets no positions either) the header is what it was.
    #[test]
    fn a_native_mzml_export_of_an_imaging_run_declares_ims_and_states_its_grid() {
        let (dir, _cleanup) = trace_scratch("native-imaging");
        let input = dir.join("run.raw");
        std::fs::create_dir_all(&input).unwrap();
        let pixel = |i: usize| {
            let mut spec = spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i);
            spec.description_mut().id = format!("scan={}", i + 1); // the index is keyed by id
            spec.description_mut().ms_level = 1;
            let mut scan = mzdata::spectrum::ScanEvent::default();
            scan.add_param(Param::builder().name("position x").curie(mzdata::curie!(IMS:1000050)).value(i as i64 + 1).build());
            scan.add_param(Param::builder().name("position y").curie(mzdata::curie!(IMS:1000051)).value(1).build());
            spec.description_mut().acquisition.scans.push(scan);
            Ok(spec)
        };
        let mut grid = mzdata::meta::ScanSettings { id: "scansettings1".into(), ..Default::default() };
        grid.add_param(Param::builder().name("max count of pixels x").curie(mzdata::curie!(IMS:1000042)).value(3).build());
        grid.add_param(Param::builder().name("max count of pixels y").curie(mzdata::curie!(IMS:1000043)).value(1).build());

        let out = dir.join("imaging.mzML");
        super::write_native_mzml_with(&input, &out, 3, Some(grid), pixel).unwrap();
        let xml = std::fs::read_to_string(&out).unwrap();
        let header = &xml[..xml.find("<run ").unwrap()];
        assert!(header.contains("<cvList count=\"3\">") && header.contains("<cv id=\"IMS\" fullName=\"Imaging Mass Spectrometry Ontology\""), "{header}");
        assert!(header.contains("/2c28b05ca297430303627d8c7d192cac1a2b1374/imagingMS.obo"), "pinned, as the archive's cv_list has it: {header}");
        assert!(header.contains("<scanSettingsList count=\"1\">") && header.contains("accession=\"IMS:1000042\""), "{header}");
        assert_eq!(xml.matches("accession=\"IMS:1000050\"").count(), 3);
        // The index points at its elements, which the header's growth moved.
        let mut offsets = 0;
        for (at, open) in xml.match_indices("<offset idRef=\"") {
            let (id, rest) = xml[at + open.len()..].split_once("\">").unwrap();
            let offset: usize = rest[..rest.find('<').unwrap()].parse().unwrap();
            let element = xml[offset..].trim_start();
            assert!(element.starts_with("<spectrum ") || element.starts_with("<chromatogram "), "{id}: {:?}", &element[..30]);
            assert!(element[..element.find('>').unwrap()].contains(&format!("id=\"{id}\"")), "{id}");
            offsets += 1;
        }
        assert_eq!(offsets, 3 + 2, "three spectra, TIC and BPC");

        let plain = dir.join("plain.mzML");
        super::write_native_mzml(&input, &plain, 3, |i| Ok(spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i))).unwrap();
        let xml = std::fs::read_to_string(&plain).unwrap();
        assert!(xml.contains("<cvList count=\"2\">") && !xml.contains("IMS") && !xml.contains("<scanSettingsList"), "{}", &xml[..xml.find("<run ").unwrap()]);
        // These three state no MS level: nothing is summed over them, and a run without a
        // chromatogram has no list of them and no index of them.
        assert!(!xml.contains("<chromatogram") && xml.contains("<indexList count=\"1\">"), "{}", &xml[xml.find("</spectrumList>").unwrap()..]);
    }

    /// The mzML export of an archive holding device traces converts back, into an archive and into
    /// an mzML. mzdata's mzML reader has no case for the `pressure array` (MS:1000821), `flow rate
    /// array` (MS:1000820) and `temperature array` (MS:1000822) the export writes: each came back
    /// untyped, and the schema sampler and both writers panicked naming it — exit 134, nothing
    /// written, on the export of every archive with HyStar traces. Every trace keeps its type, its
    /// value array's type and unit, and its (time, value) pairs through both hops, a psi and a
    /// pascal pressure trace side by side; the device arrays stay auxiliary arrays, and the mzML hop
    /// still states each chromatogram's type.
    #[test]
    fn an_mzml_export_of_device_traces_converts_back() {
        use mzdata::params::Unit;
        use mzdata::spectrum::ChromatogramType;
        use mzpeak_prototyping::MzPeakReader;

        let (dir, _cleanup) = trace_scratch("reimport");
        let seconds = [120.0, 180.0, 240.0];
        let dot_d = hystar_dot_d(
            &dir,
            &[
                (1, "Pump HP:Pressure - [bar]", 9999, 3, &seconds, &[180.0, 170.02, 160.5]),
                (2, "Pressure - [psi]", 4, 0, &seconds, &[3785.5, 3783.25, 3779.75]),
                (3, "Pump HP:Actual flow - [µL/min]", 9999, 2, &seconds, &[4.25, 4.5, 4.75]),
                (4, "Oven temperature - [°C]", 7, 5, &seconds, &[50.0, 50.5, 51.0]),
                (5, "Fraction A - [%]", 5, 4, &seconds, &[1.0, 2.0, 3.0]),
            ],
        );
        let value_arrays = [
            ("Pump HP:Pressure - [bar]", ArrayType::PressureArray),
            ("Pressure - [psi]", ArrayType::PressureArray),
            ("Pump HP:Actual flow - [µL/min]", ArrayType::FlowRateArray),
            ("Oven temperature - [°C]", ArrayType::TemperatureArray),
            // A non-standard array by its name: as a column it read back without one.
            ("Fraction A - [%]", ArrayType::nonstandard("Fraction A - [%]")),
        ];
        // Each trace as its chromatogram type, its value array's unit and its (time, value) pairs.
        type Trace = (ChromatogramType, Unit, Vec<(f64, f64)>);
        let of_archive = |archive: &std::path::Path| -> Vec<Trace> {
            let mut r = MzPeakReader::new(archive).unwrap();
            let chroms: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
            value_arrays
                .iter()
                .map(|(id, value_type)| {
                    let c = chroms.iter().find(|c| c.id() == *id).unwrap_or_else(|| panic!("{}: no chromatogram {id}", archive.display()));
                    let times = c.arrays.get(&ArrayType::TimeArray).expect("a time array").to_f64().unwrap().to_vec();
                    let value = c.arrays.get(value_type).unwrap_or_else(|| {
                        let held: Vec<String> = c.arrays.iter().map(|(t, a)| format!("{t:?} in {:?}", a.unit)).collect();
                        panic!("{}: {id} has no {value_type:?}, only {held:?}", archive.display())
                    });
                    let values = value.to_f64().unwrap().to_vec();
                    assert_eq!(times.len(), values.len(), "{}: {id} pairs its times and values", archive.display());
                    (c.chromatogram_type(), value.unit, times.into_iter().zip(values).collect())
                })
                .collect()
        };

        let archive = dir.join("run.mzpeak");
        write_trace_archive(&dot_d, &archive);
        let want = of_archive(&archive);
        assert_eq!(
            want.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(),
            [
                (ChromatogramType::PressureChromatogram, Unit::Pascal),
                (ChromatogramType::PressureChromatogram, Unit::Psi),
                (ChromatogramType::FlowRateChromatogram, Unit::MicrolitersPerMinute),
                (ChromatogramType::TemperatureChromatogram, Unit::Celsius),
                (ChromatogramType::Unknown, Unit::Percent),
            ],
            "the source archive holds the traces this test is about"
        );

        let export = dir.join("run.mzML");
        super::filter_mzpeak_to_mzml(&archive, &export, &super::filter::FilterOpts::default()).unwrap();
        let back = dir.join("back.mzpeak");
        super::convert_file(&export, &back, None, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, None)
            .expect("the export converts back into an archive");
        assert_eq!(of_archive(&back), want, "mzML → mzPeak keeps every trace");
        // No device value array is a column of the chromatogram facet, the non-standard one
        // included: each is an auxiliary array in its own unit and data type, under its own name, as
        // the native lane stores it.
        let other_columns = |archive: &std::path::Path, into: &str| -> Vec<String> {
            use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
            let scratch = dir.join(into);
            std::fs::create_dir_all(&scratch).unwrap();
            let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
            let facet = extract_zip_entry(&mut zip, "chromatograms_data.parquet", &scratch);
            let builder = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(&facet).unwrap()).unwrap();
            leaf_column_names(builder.schema())
                .into_iter()
                .filter(|c| !["chromatogram_index", "time", "intensity"].contains(&c.as_str()))
                .collect()
        };
        assert_eq!(other_columns(&back, "back-facet"), Vec::<String>::new(), "no device array is a column");
        // The archive converted back exports and converts again. A device array sampled into a column
        // came back from the first hop without its name, went out as a `non-standard data array`
        // with no value, and came in again as a column named ''.
        let again = dir.join("back.mzML");
        super::filter_mzpeak_to_mzml(&back, &again, &super::filter::FilterOpts::default()).unwrap();
        let back_again = dir.join("back-again.mzpeak");
        super::convert_file(&again, &back_again, None, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, None)
            .expect("the second export converts back too");
        assert_eq!(of_archive(&back_again), want, "a second round trip keeps every trace");
        assert_eq!(other_columns(&back_again, "back-again-facet"), Vec::<String>::new(), "no device array is a column");

        let hop = dir.join("hop.mzML");
        super::convert_to_mzml(&export, &hop, false, None).expect("the export converts into an mzML");
        let xml = std::fs::read_to_string(&hop).unwrap();
        let element = |id: &str| {
            let start = xml.find(&format!("<chromatogram id=\"{id}\"")).unwrap_or_else(|| panic!("no chromatogram {id}"));
            &xml[start..start + xml[start..].find("</chromatogram>").unwrap()]
        };
        let psi = element("Pressure - [psi]");
        assert!(psi.contains("accession=\"MS:1000821\"") && psi.contains("unitAccession=\"UO:0010052\""), "a pressure array in psi: {psi}");
        assert!(!psi.contains("MS:1000786"), "not a non-standard array: {psi}");
        assert_eq!(psi.matches("accession=\"MS:1003019\"").count(), 1, "still a pressure chromatogram, stated once: {psi}");
        let hop_archive = dir.join("hop.mzpeak");
        super::convert_file(&hop, &hop_archive, None, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, None)
            .expect("the mzML → mzML output converts too");
        assert_eq!(of_archive(&hop_archive), want, "mzML → mzML keeps every trace");
    }

    /// What mzdata's mzML reader hands over for an array type it has no case for — the array named
    /// `ArrayType::Unknown`, the type's cvParam among its parameters — through
    /// [`super::readable_chromatogram_arrays`]: a type mzdata knows becomes the array's type and
    /// unit; an accession it does not know, a bare userParam or no parameter at all a non-standard
    /// array; a type the chromatogram already holds does not replace that array. The mzML lane's
    /// writer and the mzPeak lane's sampler and writer, which each panicked on such an array, take
    /// all of them.
    #[test]
    fn unreadable_chromatogram_arrays_get_names_the_writers_accept() {
        use mzdata::params::Unit;
        use mzdata::spectrum::ChromatogramDescription;
        use mzpeak_prototyping::MzPeakReader;

        let bytes = |v: &[f32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        let chromatogram = |id: &str, typed: Option<ArrayType>, params: Vec<Param>| {
            let mut arrays = BinaryArrayMap::new();
            let times: Vec<u8> = [1.0f64, 2.0].iter().flat_map(|x| x.to_ne_bytes()).collect();
            arrays.add(DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, times));
            if let Some(t) = typed {
                arrays.add(DataArray::wrap(&t, BinaryDataArrayType::Float32, bytes(&[7.0, 8.0])));
            }
            let mut unknown = DataArray::wrap(&ArrayType::Unknown, BinaryDataArrayType::Float32, bytes(&[1.0, 2.0]));
            unknown.params = (!params.is_empty()).then(|| Box::new(params));
            arrays.add(unknown);
            super::Chromatogram::new(ChromatogramDescription { id: id.to_string(), ..Default::default() }, arrays)
        };
        let pressure = || Param::builder().name("pressure array").curie(mzdata::curie!(MS:1000821)).unit(Unit::Psi).build();
        let raw = || {
            vec![
                chromatogram("pressure", None, vec![Param::builder().name("Instrument").value("pump").build(), pressure()]),
                chromatogram("noise", None, vec![Param::builder().name("noise array").curie(mzdata::curie!(MS:1002742)).build()]),
                chromatogram("user", None, vec![Param::builder().name("pump speed").build()]),
                chromatogram("bare", None, vec![]),
                chromatogram("second pressure", Some(ArrayType::PressureArray), vec![pressure()]),
            ]
        };
        // (array type, unit, values, parameters left) of every array but the times.
        type Arrays = Vec<(ArrayType, Unit, Vec<f32>, usize)>;
        let arrays = |c: &super::Chromatogram| -> Arrays {
            let mut v: Arrays = c
                .arrays
                .iter()
                .filter(|(t, _)| **t != ArrayType::TimeArray)
                .map(|(t, a)| (t.clone(), a.unit, a.to_f32().unwrap().to_vec(), a.params.as_ref().map_or(0, |p| p.len())))
                .collect();
            v.sort_by_key(|a| format!("{:?}", a.0));
            v
        };
        let named: Vec<super::Chromatogram> = raw().into_iter().map(super::readable_chromatogram_arrays).collect();
        assert_eq!(
            named.iter().map(arrays).collect::<Vec<_>>(),
            [
                vec![(ArrayType::PressureArray, Unit::Psi, vec![1.0, 2.0], 1)],
                vec![(ArrayType::nonstandard("noise array"), Unit::Unknown, vec![1.0, 2.0], 0)],
                vec![(ArrayType::nonstandard("pump speed"), Unit::Unknown, vec![1.0, 2.0], 0)],
                vec![(ArrayType::nonstandard("unknown array"), Unit::Unknown, vec![1.0, 2.0], 0)],
                vec![(ArrayType::nonstandard("pressure array"), Unit::Psi, vec![1.0, 2.0], 0), (ArrayType::PressureArray, Unit::Unknown, vec![7.0, 8.0], 0)],
            ]
        );
        assert!(named.iter().all(|c| !c.arrays.has_array(&ArrayType::Unknown)));

        let mut mzml = mzdata::io::mzml::MzMLWriter::new(std::io::sink());
        mzml.set_spectrum_count(0);
        mzml.start_spectrum_list().unwrap();
        super::write_source_chromatograms_mzml(&mut mzml, raw().into_iter()).expect("the mzML lane writes them");

        // The mzPeak lane, on what an mzML can hand it: the fifth case's typed pressure array beside
        // an unreadable one cannot come from mzdata's mzML reader, and sampled into a column it takes
        // the renamed psi array in, which then reads back without its unit.
        let from_mzml = || raw().into_iter().take(4);
        let (dir, _cleanup) = trace_scratch("unknown-arrays");
        let path = dir.join("unknown.mzpeak");
        let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
            .chromatogram_chunked_encoding(None)
            .sample_array_types_from_chromatograms(from_mzml().map(super::schema_sample_chromatogram))
            .build(std::fs::File::create(&path).unwrap(), true);
        let _ = super::fixup_run_metadata(&mut writer, &dir);
        super::finish_chromatograms(&mut writer, &dir, &super::Ms1Chroms::default(), from_mzml(), false).expect("the mzPeak lane writes them");
        writer.finish_parquet().unwrap().finish().unwrap();
        let mut r = MzPeakReader::new(&path).unwrap();
        let back: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
        let array = |id: &str, t: ArrayType| {
            let a = back.iter().find(|c| c.id() == id).unwrap_or_else(|| panic!("no chromatogram {id}")).arrays.get(&t).unwrap_or_else(|| panic!("{id}: no {t:?}"));
            (a.unit, a.to_f32().unwrap().to_vec())
        };
        assert_eq!(array("pressure", ArrayType::PressureArray), (Unit::Psi, vec![1.0, 2.0]));
        assert_eq!(array("noise", ArrayType::nonstandard("noise array")), (Unit::Unknown, vec![1.0, 2.0]));
    }

    /// [`super::unit_keeping_chromatogram_arrays`]: an `intensity array` in a unit that is no count
    /// becomes the array of its chromatogram's kind — pressure, flow rate, temperature — or a
    /// non-standard array named after the chromatogram, with its unit, type and values untouched;
    /// counts, and an array that states no unit, stay the intensity. Through the mzPeak writer the
    /// trace reads back in its unit, where the shared `intensity` column said detector counts.
    #[test]
    fn a_device_trace_s_intensity_array_keeps_its_unit() {
        use mzdata::params::Unit;
        use mzdata::spectrum::{ChromatogramDescription, ChromatogramType as C};
        use mzpeak_prototyping::MzPeakReader;

        let chromatogram = |id: &str, kind: C, unit: Unit| {
            let mut arrays = BinaryArrayMap::new();
            let times: Vec<u8> = [1.0f64, 2.0].iter().flat_map(|x| x.to_ne_bytes()).collect();
            let mut time = DataArray::wrap(&ArrayType::TimeArray, BinaryDataArrayType::Float64, times);
            time.unit = Unit::Minute;
            arrays.add(time);
            let values: Vec<u8> = [3.5f32, 4.5].iter().flat_map(|x| x.to_ne_bytes()).collect();
            let mut intensity = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, values);
            intensity.unit = unit;
            arrays.add(intensity);
            super::Chromatogram::new(ChromatogramDescription { id: id.to_string(), chromatogram_type: kind, ..Default::default() }, arrays)
        };
        let cases = || {
            vec![
                (chromatogram("TIC", C::TotalIonCurrentChromatogram, Unit::DetectorCounts), ArrayType::IntensityArray),
                (chromatogram("unstated", C::Unknown, Unit::Unknown), ArrayType::IntensityArray),
                (chromatogram("Column Pressure (channel 1)", C::PressureChromatogram, Unit::Pascal), ArrayType::PressureArray),
                (chromatogram("Pump A Flowrate (channel 2)", C::FlowRateChromatogram, Unit::MicrolitersPerMinute), ArrayType::FlowRateArray),
                (chromatogram("Column oven", C::TemperatureChromatogram, Unit::Celsius), ArrayType::TemperatureArray),
                (chromatogram("UV 272 nm", C::AbsorptionChromatogram, Unit::AbsorbanceUnit), ArrayType::nonstandard("UV 272 nm")),
                (chromatogram("Solvent B", C::Unknown, Unit::Percent), ArrayType::nonstandard("Solvent B")),
                (chromatogram("", C::Unknown, Unit::Percent), ArrayType::nonstandard("trace")),
            ]
        };
        for (chrom, expected) in cases() {
            let unit = chrom.arrays.get(&ArrayType::IntensityArray).unwrap().unit;
            let kept = super::unit_keeping_chromatogram_arrays(chrom, false);
            assert_eq!(kept.arrays.len(), 2, "{}", kept.id());
            let a = kept.arrays.get(&expected).unwrap_or_else(|| panic!("{}: no {expected:?}", kept.id()));
            assert_eq!((a.unit, a.dtype, a.to_f32().unwrap().to_vec()), (unit, BinaryDataArrayType::Float32, vec![3.5, 4.5]), "{}", kept.id());
        }
        // A chromatogram that already holds an array of the kind keeps both as they are.
        let mut both = chromatogram("pressure", C::PressureChromatogram, Unit::Pascal);
        both.arrays.add(DataArray::wrap(&ArrayType::PressureArray, BinaryDataArrayType::Float32, Vec::new()));
        assert!(super::unit_keeping_chromatogram_arrays(both, false).arrays.has_array(&ArrayType::IntensityArray));

        // Sampled for the schema, a pascal trace leaves no `intensity` column in pascal behind.
        let sampled = super::schema_sample_chromatogram(chromatogram("p", C::PressureChromatogram, Unit::Pascal));
        assert!(sampled.arrays.iter().all(|(t, _)| *t == ArrayType::TimeArray));

        // An intensity in another intensity unit, and an ion current whatever unit it states, stay
        // the `intensity array`: moved like a trace, a TIC in counts per second had no intensity
        // left. mzML carries an explicit unit note, and the archive samples the original unit.
        let noted = |c: &super::Chromatogram| -> Vec<String> {
            c.params().iter().filter(|p| p.name == super::INTENSITY_ARRAY_UNIT).map(|p| p.value.to_string()).collect()
        };
        for (chrom, accession) in [
            (chromatogram("tic", C::TotalIonCurrentChromatogram, Unit::CountsPerSecond), "MS:1000814"),
            (chromatogram("relative", C::Unknown, Unit::PercentBasePeak), "MS:1000132"),
            (chromatogram("relative x100", C::Unknown, Unit::PercentBasePeakTimes100), "MS:1000905"),
            (chromatogram("srm", C::SelectedReactionMonitoringChromatogram, Unit::Volt), "UO:0000218"),
        ] {
            let kept = super::unit_keeping_chromatogram_arrays(chrom, true);
            assert!(kept.arrays.has_array(&ArrayType::IntensityArray) && kept.arrays.len() == 2, "{}", kept.id());
            assert_eq!(noted(&kept), [accession], "{}", kept.id());
            assert!(super::intensity_unit_is_a_parameter(&kept));
            let sampled = super::schema_sample_chromatogram(kept.clone());
            assert_eq!(sampled.arrays.get(&ArrayType::IntensityArray).unwrap().unit, Unit::from_accession(accession), "{}", kept.id());
            // Read back from the export: the unit note stays unique.
            let again = super::unit_keeping_chromatogram_arrays(kept, true);
            assert!(again.arrays.has_array(&ArrayType::IntensityArray) && noted(&again) == [accession], "{}", again.id());
        }
        // A unit mzdata has no `Unit` for comes noted by `chromatograms_by_index`, on an array that
        // reads as stating none: a trace is moved (the parameter states its unit), an ion current
        // stays; and a noted intensity unit on such an array (an archive column without a unit)
        // stays the intensity too.
        let with_note = |id: &str, kind: C, accession: &str| {
            let mut c = chromatogram(id, kind, Unit::Unknown);
            c.description_mut().add_param(Param::new_key_value(super::INTENSITY_ARRAY_UNIT, mzdata::params::Value::String(accession.to_string())));
            super::unit_keeping_chromatogram_arrays(c, true)
        };
        let moved = with_note("ELSD", C::Unknown, "UO:0000095");
        assert!(moved.arrays.has_array(&ArrayType::nonstandard("ELSD")) && !moved.arrays.has_array(&ArrayType::IntensityArray));
        assert_eq!(noted(&moved), ["UO:0000095"]);
        assert!(with_note("sic", C::SelectedIonCurrentChromatogram, "UO:0000095").arrays.has_array(&ArrayType::IntensityArray));
        assert!(with_note("rate", C::Unknown, "MS:1000814").arrays.has_array(&ArrayType::IntensityArray));

        let source = || cases().into_iter().take(7).map(|(c, _)| c);
        let (dir, _cleanup) = trace_scratch("trace-units");
        let path = dir.join("units.mzpeak");
        let mut writer = super::MzPeakWriterType::<std::fs::File>::builder()
            .chromatogram_chunked_encoding(None)
            .sample_array_types_from_chromatograms(source().map(super::schema_sample_chromatogram))
            .build(std::fs::File::create(&path).unwrap(), true);
        let _ = super::fixup_run_metadata(&mut writer, &dir);
        super::finish_chromatograms(&mut writer, &dir, &super::Ms1Chroms::default(), source(), false).unwrap();
        writer.finish_parquet().unwrap().finish().unwrap();
        let mut r = MzPeakReader::new(&path).unwrap();
        let back: Vec<_> = (0..r.len_chromatograms()).map(|i| r.get_chromatogram(i).unwrap()).collect();
        for (id, kind, unit) in [
            ("TIC", ArrayType::IntensityArray, Unit::DetectorCounts),
            ("Column Pressure (channel 1)", ArrayType::PressureArray, Unit::Pascal),
            ("Pump A Flowrate (channel 2)", ArrayType::FlowRateArray, Unit::MicrolitersPerMinute),
            ("Column oven", ArrayType::TemperatureArray, Unit::Celsius),
            ("UV 272 nm", ArrayType::nonstandard("UV 272 nm"), Unit::AbsorbanceUnit),
            ("Solvent B", ArrayType::nonstandard("Solvent B"), Unit::Percent),
        ] {
            let c = back.iter().find(|c| c.id() == id).unwrap_or_else(|| panic!("no chromatogram {id}"));
            let a = c.arrays.get(&kind).unwrap_or_else(|| panic!("{id}: no {kind:?}"));
            assert_eq!((a.unit, a.to_f32().unwrap().to_vec()), (unit, vec![3.5, 4.5]), "{id}");
        }
    }

    /// [`super::mzml_start_time`]: a stamp with an offset is the run's start time; one without is
    /// the `acquisition_time` block, the run's time left null; a run that already has a time, and a
    /// source that states no stamp, are left alone.
    #[test]
    fn an_mzml_start_time_stamp_becomes_the_start_time_or_the_block() {
        use mzdata::meta::MSDataFileMetadata;
        let meta = || mzdata::io::mzml::MzMLWriter::new(std::io::sink());

        let mut zoned = meta();
        assert!(super::mzml_start_time(&mut zoned, Some("2009-08-11T15:59:44+02:00"), "mzML").is_none());
        assert_eq!(zoned.run_description().unwrap().start_time.unwrap().to_rfc3339(), "2009-08-11T15:59:44+02:00");

        let mut unzoned = meta();
        let (key, block) = super::mzml_start_time(&mut unzoned, Some("2009-08-11T15:59:44"), "imzML").unwrap();
        assert_eq!(key, "acquisition_time");
        assert_eq!((block["wall_clock"].as_str(), block["zone"].as_str(), block["source"].as_str()), (Some("2009-08-11T15:59:44"), Some("unstated"), Some("imzML run startTimeStamp")));
        assert!(unzoned.run_description().unwrap().start_time.is_none(), "no offset is made up");

        assert!(super::mzml_start_time(&mut zoned, Some("2001-01-01T00:00:00"), "mzML").is_none(), "the run has a time");
        assert!(super::mzml_start_time(&mut meta(), None, "mzML").is_none());
        let (_, odd) = super::mzml_start_time(&mut meta(), Some("June 27th"), "mzML").unwrap();
        assert_eq!((odd["stated"].as_str(), odd.get("wall_clock")), (Some("June 27th"), None));
    }

    /// Each chromatogram type's cvParam is the PSI-MS term `psi-ms.obo` names, and reads back as that
    /// type — not mzdata's `ChromatogramType::to_curie`, whose selected-ion-monitoring and
    /// selected-reaction-monitoring accessions are two instrument models.
    #[test]
    fn chromatogram_type_params_are_the_psi_ms_terms() {
        use mzdata::spectrum::ChromatogramType as C;
        for (kind, name, accession) in [
            (C::TotalIonCurrentChromatogram, "total ion current chromatogram", "MS:1000235"),
            (C::BasePeakChromatogram, "basepeak chromatogram", "MS:1000628"),
            (C::SelectedIonCurrentChromatogram, "selected ion current chromatogram", "MS:1000627"),
            (C::SelectedIonMonitoringChromatogram, "selected ion monitoring chromatogram", "MS:1001472"),
            (C::SelectedReactionMonitoringChromatogram, "selected reaction monitoring chromatogram", "MS:1001473"),
            (C::AbsorptionChromatogram, "absorption chromatogram", "MS:1000812"),
            (C::EmissionChromatogram, "emission chromatogram", "MS:1000813"),
            (C::ElectromagneticRadiationChromatogram, "electromagnetic radiation chromatogram", "MS:1000811"),
            (C::FlowRateChromatogram, "flow rate chromatogram", "MS:1003020"),
            (C::PressureChromatogram, "pressure chromatogram", "MS:1003019"),
            (C::TemperatureChromatogram, "temperature chromatogram", "MS:1002715"),
        ] {
            let p = super::chromatogram_type_param(kind).unwrap_or_else(|| panic!("no term for {kind:?}"));
            assert_eq!((p.name.as_str(), p.curie().map(|c| c.to_string())), (name, Some(accession.to_string())), "{kind:?}");
            assert_eq!(p.curie().and_then(C::from_curie), Some(kind), "{accession} reads back as {kind:?}");
        }
        assert!(super::chromatogram_type_param(C::Unknown).is_none());
    }

    /// An archive spectrum as the vendored reader hands it over, without its scans facet: one default
    /// scan at time 0, the time a spectrum-level `scan start time`, and a scan 1/K0 twice, the second
    /// under the reader's label. The export states the time on the scan alone and the 1/K0 once, under
    /// PSI-MS's name; a second `window group`-like uncontrolled param and a different value stay.
    #[test]
    fn reader_terms_are_put_right_for_the_mzml_export() {
        use mzdata::curie;
        use mzdata::params::Unit;
        let k0 = |name: &str, v: f64| {
            Param::builder().name(name).curie(curie!(MS:1002815)).value(v).unit(Unit::VoltSecondPerSquareCentimeter).build()
        };
        let mut descr = SpectrumDescription::default();
        descr.add_param(Param::builder().name("scan start time").curie(curie!(MS:1000016)).value(5.8905).unit(Unit::Minute).build());
        let scan = descr.acquisition.first_scan_mut().unwrap();
        assert_eq!(scan.start_time, 0.0);
        scan.add_param(k0("inverse reduced ion mobility", 1.3323874701174356));
        scan.add_param(Param::new_key_value("window group", 1i64));
        scan.add_param(k0("inverse reduced ion mobility drift time", 1.3323874701174356));
        scan.add_param(k0("inverse reduced ion mobility drift time", 1.1));
        super::correct_reader_terms(&mut descr);
        assert!(descr.params.iter().all(|p| p.curie() != Some(curie!(MS:1000016))));
        let scan = descr.acquisition.first_scan().unwrap();
        assert_eq!(scan.start_time, 5.8905);
        let names: Vec<(&str, String)> = scan.params().iter().map(|p| (p.name.as_str(), p.value.to_string())).collect();
        assert_eq!(
            names,
            [
                ("inverse reduced ion mobility", "1.3323874701174356".to_string()),
                ("window group", "1".to_string()),
                ("inverse reduced ion mobility", "1.1".to_string()),
            ]
        );
    }

    /// A spectrum-level `scan start time` that becomes the scan's time is converted by its own unit:
    /// a scan's time is in minutes, and one stated in seconds (or milliseconds) used to land on the
    /// scan as that many minutes, 60× (60,000×) too late. A time without a unit is minutes.
    #[test]
    fn a_spectrum_level_time_reaches_the_scan_in_minutes() {
        use mzdata::curie;
        use mzdata::params::Unit;
        let moved = |value: f64, unit: Unit| {
            let mut descr = SpectrumDescription::default();
            descr.acquisition.scans.clear();
            descr.add_param(Param::builder().name("scan start time").curie(curie!(MS:1000016)).value(value).unit(unit).build());
            super::correct_reader_terms(&mut descr);
            assert!(descr.params.iter().all(|p| p.curie() != Some(curie!(MS:1000016))));
            descr.acquisition.first_scan().unwrap().start_time
        };
        assert_eq!(moved(353.43, Unit::Second), 353.43 / 60.0);
        assert_eq!(moved(353_430.0, Unit::Millisecond), 353_430.0 / 60_000.0);
        assert_eq!(moved(5.8905, Unit::Minute), 5.8905);
        assert_eq!(moved(5.8905, Unit::Unknown), 5.8905);
    }

    /// A lane that writes no chromatogram of its own (the Agilent profile lane; the native lane on a
    /// source that is not a directory) ends in `finish_mzml`, where mzdata's close used to write the
    /// TIC and base-peak pair in spectrum order: three spectra at 5.8905, 0.0, 0.7008 min gave that
    /// time array. Now both are in time order, each point keeping its intensity.
    #[test]
    fn the_mzml_epilogue_writes_the_summed_chromatograms_in_time_order() {
        use mzdata::spectrum::SignalContinuity;
        let (dir, _cleanup) = trace_scratch("epilogue-order");
        let output = dir.join("out.mzML");
        let tmp = super::mzml_tmp_path(&output);
        let guard = super::TmpGuard::new(&tmp);
        let mut w = mzdata::io::mzml::MzMLWriter::new(super::mzml_sink(&tmp, None, &Default::default(), Vec::new()).unwrap());
        w.set_spectrum_count(3);
        for (i, (time, intensity)) in [(5.8905, 30.0f32), (0.0, 10.0), (0.7008, 20.0)].into_iter().enumerate() {
            let mut descr = SpectrumDescription { id: format!("scan={}", i + 1), index: i, ms_level: 1, ..Default::default() };
            descr.signal_continuity = SignalContinuity::Centroid;
            descr.acquisition.first_scan_mut().unwrap().start_time = time;
            let mut arrays = BinaryArrayMap::new();
            let mut mz = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
            mz.extend(&[100.0f64, 200.0]).unwrap();
            arrays.add(mz);
            let mut int = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
            int.extend(&[intensity, 1.0]).unwrap();
            arrays.add(int);
            mzdata::prelude::SpectrumWriter::write(&mut w, &MultiLayerSpectrum::new(descr, Some(arrays), None, None)).unwrap();
        }
        super::finish_mzml(w, guard, &output).unwrap();
        let mut r = mzdata::io::mzml::MzMLReader::open_path(&output).unwrap();
        let chroms: Vec<super::Chromatogram> = (0..r.count_chromatograms()).map(|i| r.get_chromatogram_by_index(i).unwrap()).collect();
        assert_eq!(chroms.iter().map(|c| c.id()).collect::<Vec<_>>(), ["TIC", "BPC"]);
        let points = |c: &super::Chromatogram| {
            let t = c.arrays.get(&ArrayType::TimeArray).unwrap().to_f64().unwrap().to_vec();
            let v = c.arrays.get(&ArrayType::IntensityArray).unwrap().to_f32().unwrap().to_vec();
            (t, v)
        };
        assert_eq!(points(&chroms[0]), (vec![0.0, 0.7008, 5.8905], vec![11.0, 21.0, 31.0]));
        assert_eq!(points(&chroms[1]), (vec![0.0, 0.7008, 5.8905], vec![10.0, 20.0, 30.0]));
    }

    /// mzML → mzML keeps each chromatogram's type term. mzdata's reader moves it into the typed
    /// field and its writer writes the parameters alone, so tiny.pwiz's selected ion current trace
    /// came out with none.
    #[test]
    fn mzml_to_mzml_keeps_the_chromatogram_type() {
        let dir = scratch("chromatogram-type");
        let _cleanup = RmDir(dir.clone());
        let out = dir.join("tiny.mzML");
        super::convert_to_mzml(std::path::Path::new(TINY), &out, false, None).expect("tiny.pwiz → mzML");
        let xml = std::fs::read_to_string(&out).unwrap();
        let start = xml.find("<chromatogram id=\"sic\"").expect("the sic trace");
        let sic = &xml[start..start + xml[start..].find("</chromatogram>").unwrap()];
        assert_eq!(sic.matches("accession=\"MS:1000627\"").count(), 1, "one selected ion current chromatogram term: {sic}");
    }

    /// The run-metadata normaliser on what mzdata's readers actually hand over: a Thermo-style
    /// `file:////Users/…` location, a TDF-style full-path `run.id`, and a `default_instrument_id`
    /// of 0 against an EMPTY instrument list (the published-corpus defects M2/M34). The id must come
    /// out as an INTEGER that resolves — the spec requires the field — so an empty list gains an
    /// empty configuration `0` (0.10.0's `null` failed the validator's schema check).
    #[test]
    fn fixup_run_metadata_strips_paths_and_never_mints_a_dangling_instrument() {
        use mzdata::meta::SourceFile;
        let input = std::path::Path::new("/Users/someone/data/PXD018751/SZB8102938.raw");
        let mut w = mzdata::io::mzml::MzMLWriter::new(std::io::sink());
        w.file_description_mut().source_files.push(SourceFile {
            name: "SZB8102938.raw".into(),
            location: "file:////Users/someone/data/PXD018751".into(),
            id: "RAW1".into(),
            ..Default::default()
        });
        w.file_description_mut().source_files.push(SourceFile {
            name: "remote.raw".into(),
            location: "https://ftp.pride.ebi.ac.uk/pride/data/archive".into(),
            id: "RAW2".into(),
            ..Default::default()
        });
        {
            let run = w.run_description_mut().unwrap();
            run.id = Some("/Users/someone/data/2485.d".into());
            run.default_instrument_id = Some(0);
        }
        assert!(w.instrument_configurations().is_empty());

        let _ = super::fixup_run_metadata(&mut w, input);

        let sfs = &w.file_description().source_files;
        assert_eq!(sfs.len(), 2, "no source file synthesised when the reader supplied some");
        assert_eq!(sfs[0].location, "file://", "operator directory reduced to the bare authority");
        assert_eq!(sfs[0].name, "SZB8102938.raw", "the name is the provenance and stays");
        assert_eq!(sfs[1].location, "https://ftp.pride.ebi.ac.uk/pride/data/archive", "a remote locator is not a path");
        let run = w.run_description().unwrap();
        assert_eq!(run.id.as_deref(), Some("SZB8102938"), "path-shaped run.id reset to the input stem");
        assert_eq!(run.default_instrument_id, Some(0), "the required integer, pointing at a real entry");
        assert_eq!(run.default_source_file_id.as_deref(), Some("RAW1"));
        assert_eq!(
            w.instrument_configurations().keys().copied().collect::<Vec<_>>(),
            vec![0],
            "an instrument-less run gets one empty configuration so the reference resolves"
        );
        assert!(w.instrument_configurations()[&0].components.is_empty() && w.instrument_configurations()[&0].params.is_empty());

        // With a list present, an inherited id that resolves is kept and one that does not is
        // clamped onto a real configuration.
        let mut w = mzdata::io::mzml::MzMLWriter::new(std::io::sink());
        w.instrument_configurations_mut()
            .insert(3, mzdata::meta::InstrumentConfiguration { id: 3, ..Default::default() });
        w.run_description_mut().unwrap().default_instrument_id = Some(7);
        let _ = super::fixup_run_metadata(&mut w, input);
        assert_eq!(w.run_description().unwrap().default_instrument_id, Some(3), "dangling 7 clamped to 3");
        w.run_description_mut().unwrap().default_instrument_id = Some(3);
        let _ = super::fixup_run_metadata(&mut w, input);
        assert_eq!(w.run_description().unwrap().default_instrument_id, Some(3), "a resolving id is kept");
        assert!(!super::is_path_shaped_run_id("SZB8102938"));
        assert!(super::is_path_shaped_run_id("C:\\data\\run.d"));
        assert!(super::is_filesystem_location("/Users/x"));
        assert!(super::is_filesystem_location("FILE:///C:/x"));
        assert!(!super::is_filesystem_location("s3://bucket/key"));
    }

    fn spec_from(mzs: &[f64], intens: &[f32], index: usize)
        -> MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>
    {
        let mut arrays = BinaryArrayMap::new();
        let mut mz = DataArray::wrap(&ArrayType::MZArray, BinaryDataArrayType::Float64, Vec::new());
        mz.update_buffer(mzs).unwrap();
        arrays.add(mz);
        let mut it = DataArray::wrap(&ArrayType::IntensityArray, BinaryDataArrayType::Float32, Vec::new());
        it.update_buffer(intens).unwrap();
        arrays.add(it);
        let mut descr = SpectrumDescription::default();
        descr.index = index;
        descr.signal_continuity = mzdata::spectrum::SignalContinuity::Profile;
        MultiLayerSpectrum::new(descr, Some(arrays), None, None)
    }

    /// The tmp guard removes its file when dropped on the error path, and keeps it (renamed)
    /// after `finish`.
    #[test]
    fn tmp_guard_removes_on_drop_and_keeps_on_finish() {
        use super::TmpGuard;
        let dir = std::env::temp_dir().join(format!("mzpc-tmpguard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Error path: the guard goes out of scope without `finish`.
        let tmp = dir.join("a.mzpeak.tmp");
        {
            let _guard = TmpGuard::new(&tmp);
            std::fs::write(&tmp, b"partial").unwrap();
            assert!(tmp.exists());
        }
        assert!(!tmp.exists(), "dropped guard must remove its tmp");

        // Success path: `finish` renames and disarms.
        let tmp = dir.join("b.mzpeak.tmp");
        let out = dir.join("b.mzpeak");
        let _ = std::fs::remove_file(&out);
        let guard = TmpGuard::new(&tmp);
        std::fs::write(&tmp, b"complete").unwrap();
        guard.finish(&out).unwrap();
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&out).unwrap(), b"complete");

        // Failed rename (onto a non-empty directory): the guard is consumed by `finish` and the
        // tmp is gone with the error.
        let tmp = dir.join("c.mzpeak.tmp");
        let out = dir.join("c.mzpeak");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("occupant"), b"x").unwrap();
        let guard = TmpGuard::new(&tmp);
        std::fs::write(&tmp, b"partial").unwrap();
        assert!(guard.finish(&out).is_err());
        assert!(!tmp.exists(), "a failed rename must still remove the tmp");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `-v` report opens a native vendor reader only when the report is the whole job: under
    /// `-o` the conversion opens its own, and the `--via-msconvert` lane must not need the native
    /// stack. Without `-o` no lane runs, so `--via-msconvert` does not change that.
    /// (`report_inspect`'s Windows vendor branches follow this decision too.)
    #[test]
    fn inspection_opens_a_native_reader_only_when_inspecting_is_the_job() {
        use super::native_inspect_skip;
        assert_eq!(native_inspect_skip(false, false), None, "a bare inspection opens it");
        assert_eq!(native_inspect_skip(false, true), None, "so does one that names a lane it never runs");
        assert_eq!(
            native_inspect_skip(true, false),
            Some("native reader not opened for this report: the conversion opens it")
        );
        assert_eq!(
            native_inspect_skip(true, true),
            Some("native reader not opened: --via-msconvert reads this file through ProteoWizard")
        );
    }

    /// The report's Thermo gate asks mzdata what it would open, before anything is gunzipped. A
    /// plain `.raw` extension test missed `small.RAW.gz`, which the report then decompressed and
    /// opened through RawFileReader beside the conversion.
    #[test]
    fn the_report_knows_a_thermo_run_as_mzdata_does() {
        use super::mzdata_reads_thermo_raw;
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("mzpc-thermo-infer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW")).unwrap();
        let plain = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let gzip = |name: &str| {
            let path = dir.join(name);
            let mut enc = flate2::write::GzEncoder::new(std::fs::File::create(&path).unwrap(), flate2::Compression::default());
            enc.write_all(&raw).unwrap();
            enc.finish().unwrap();
            path
        };
        let cases = [
            (plain("small.RAW", &raw), true),
            (gzip("small.RAW.gz"), true),
            (gzip("upper.raw.GZ"), true),
            (plain("small.dat", &raw), true), // a Thermo header under another name
            (gzip("small.dat.gz"), true),
            (plain("tiny.mzML", b"<?xml version=\"1.0\"?><mzML/>"), false),
            (dir.join("missing.raw"), false),
        ];
        let seen: Vec<bool> = cases.iter().map(|(path, _)| mzdata_reads_thermo_raw(path)).collect();
        let _ = std::fs::remove_dir_all(&dir);
        for ((path, want), got) in cases.iter().zip(seen) {
            assert_eq!(got, *want, "{}", path.display());
        }
    }

    /// The installed panic hook removes the panicking thread's in-flight tmp. `mem::forget` keeps
    /// `Drop` out of this test: only the hook can remove the file here. Tests unwind, so this reaches
    /// the hook's `sweep_tmp_in_flight(false)` branch; the abort branch is the next test.
    #[test]
    fn tmp_panic_hook_sweeps_in_flight_files() {
        use super::{install_tmp_panic_hook, TmpGuard};
        install_tmp_panic_hook();
        let dir = std::env::temp_dir().join(format!("mzpc-tmphook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("panicking.mzpeak.tmp");
        std::fs::write(&tmp, b"partial").unwrap();
        let guard = TmpGuard::new(&tmp);
        std::mem::forget(guard);
        let r = std::panic::catch_unwind(|| panic!("simulated writer-open failure"));
        assert!(r.is_err());
        assert!(!tmp.exists(), "the panic hook must remove the in-flight tmp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A temp file another process writes (the Agilent host's `.bin` / `.part`) is registered with
    /// the sweep without a guard: the sweep removes it, and once forgotten it is left alone.
    #[test]
    fn tracked_host_temp_files_are_swept_until_forgotten() {
        use super::{sweep_tmp_in_flight, track_tmp_in_flight, TmpGuard};
        let dir = std::env::temp_dir().join(format!("mzpc-tracked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("mzpc-agilent-1-0.bin");
        let part = dir.join("mzpc-agilent-1-0.bin.part");
        for p in [&bin, &part] {
            std::fs::write(p, b"host output").unwrap();
            track_tmp_in_flight(p);
        }
        TmpGuard::forget_path(&bin);
        sweep_tmp_in_flight(false);
        assert!(!part.exists(), "a tracked host file is removed by the sweep");
        assert!(bin.exists(), "a forgotten one is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The branch the release binary runs (`panic = "abort"`: no destructor follows the hook).
    /// `sweep_tmp_in_flight(true)` must remove every registered tmp, including one another thread
    /// registered — the ims-compact writer thread can panic while the main thread holds the guard.
    /// It runs in a child copy of this test binary, alone: sweeping every tmp in THIS process would
    /// delete the in-flight output of whichever conversion test runs alongside.
    #[test]
    fn tmp_sweep_all_removes_every_threads_files() {
        use super::{sweep_tmp_in_flight, TmpGuard};
        const CHILD: &str = "MZPC_TEST_SWEEP_ALL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::tmp_sweep_all_removes_every_threads_files", "--test-threads", "1"])
                .env(CHILD, "1")
                .output()
                .expect("spawning the test binary");
            let log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && log.contains("1 passed"), "child run failed or ran nothing:\n{log}");
            return;
        }
        let dir = std::env::temp_dir().join(format!("mzpc-sweepall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("writer-thread.mzpeak.tmp");
        std::fs::write(&tmp, b"partial").unwrap();
        // Registered by another thread, which ends without dropping its guard.
        let path = tmp.clone();
        std::thread::spawn(move || std::mem::forget(TmpGuard::new(&path))).join().unwrap();
        sweep_tmp_in_flight(false);
        assert!(tmp.exists(), "the unwind branch sweeps only the calling thread's entries");
        sweep_tmp_in_flight(true);
        assert!(!tmp.exists(), "the abort branch must sweep every registered tmp, whichever thread registered it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The per-facet summary counters must cover the WRITTEN spectra only: the ≤ 6 schema probes
    /// `convert_vendor_reader` fetches through the same closure before the write loop used to be
    /// counted too (13,206 logged for a 13,200-spectrum Shimadzu file).
    #[test]
    fn vendor_reader_tally_counts_written_spectra_not_probes() {
        use super::{convert_vendor_reader_tallied, FacetRoutes, FacetTally, VendorHints, VendorSpectrum};
        use std::cell::Cell;

        let dir = std::env::temp_dir().join(format!("mzpc-tally-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("tally.mzpeak");
        let _ = std::fs::remove_file(&out);
        let input = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML"));

        const LEN: usize = 20;
        let calls = Cell::new(0usize);
        let tally = convert_vendor_reader_tallied(
            input,
            &out,
            None,
            1,
            None,
            false,
            VendorHints::default(),
            LEN,
            |i| {
                calls.set(calls.get() + 1);
                let mut spec = spec_from(&[100.0 + i as f64, 200.0, 300.0], &[1.0, 2.0, 3.0], i);
                spec.description_mut().id = format!("scan={}", i + 1);
                Ok(VendorSpectrum {
                    spectrum: spec,
                    routes: FacetRoutes { profile_grid: Some(i % 2 == 0), profile_span_trimmed: false },
                })
            },
        )
        .unwrap();
        // 6 probes at stride LEN/6 = 3 (indices 0,3,…,15), then the LEN written spectra.
        assert_eq!(calls.get(), LEN + 6, "closure calls = probes + written");
        assert_eq!(
            tally,
            FacetTally { profile_grid: LEN / 2, profile_f64: LEN / 2, profile_span_trimmed: 0 },
            "tally must count the written spectra only"
        );
        assert!(out.is_file());
        assert!(!dir.join("tally.mzpeak.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Bruker `.d` whose `GlobalMetadata` states an acquisition time WITHOUT an offset. The
    /// vendor-reader lanes (TSF, BAF, `--bruker-sdk`) see the directory's run metadata only through
    /// `fixup_run_metadata`, which dropped the naive-time block through 0.11.5: a null
    /// `run.start_time` and no `acquisition_time` block. The directory is synthetic, an
    /// `analysis.tsf` SQLite holding just the `GlobalMetadata` table the fixup reads.
    #[test]
    fn unzoned_vendor_directory_clock_reaches_the_index() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("unzoned-clock");
        let dot_d = dir.join("run.d");
        fs::create_dir_all(&dot_d).unwrap();
        let db = rusqlite::Connection::open(dot_d.join("analysis.tsf")).unwrap();
        db.execute_batch(
            "CREATE TABLE GlobalMetadata (Key TEXT, Value TEXT);
             INSERT INTO GlobalMetadata VALUES ('AcquisitionDateTime', '2024-10-09T09:09:26');",
        )
        .unwrap();
        drop(db);
        let out = dir.join("run.mzpeak");
        convert_vendor_reader_tallied(&dot_d, &out, None, 1, None, false, VendorHints::default(), 3, |i| {
            Ok(spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i))
        })
        .unwrap();
        let meta = index_metadata(&out);
        assert_eq!(meta["run"]["start_time"], serde_json::Value::Null, "a naive clock never becomes an instant");
        assert_eq!(meta["acquisition_time"]["wall_clock"], "2024-10-09T09:09:26", "{:#}", meta);
        assert_eq!(meta["acquisition_time"]["zone"], "unstated");
        assert_eq!(meta["acquisition_time"]["source"], "Bruker GlobalMetadata AcquisitionDateTime");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A Bruker BAF `.d` names its three members, each with its SHA-1, through the fixup every
    /// vendor-reader lane shares. The BAF lane itself runs only on Windows and Linux, so the seam is
    /// driven with synthetic spectra. Through 0.11.5 such an archive named only the `.d`, with no
    /// digest; the 0-byte `analysis.tdf` beside the `.baf` is NreB_PAS_DECONV's layout.
    #[test]
    fn baf_directory_members_are_digested_in_the_archive() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("baf-members");
        let dot_d = dir.join("run.d");
        fs::create_dir_all(&dot_d).unwrap();
        for (name, body) in [
            ("analysis.baf", &b"baf"[..]),
            ("analysis.baf_idx", b"idx"),
            ("analysis.baf_xtr", b"xtr"),
            ("analysis.tdf", b""),
        ] {
            fs::write(dot_d.join(name), body).unwrap();
        }
        let out = dir.join("run.mzpeak");
        // What `convert_baf` hands over for a baf2sql cache whose `Properties` table is missing or
        // unreadable: still a model term with a name, never the writer's valueless placeholder.
        let hints = VendorHints {
            run_metadata: Some(crate::vendor::baf_properties_metadata(&Default::default())),
            ..VendorHints::default()
        };
        convert_vendor_reader_tallied(&dot_d, &out, None, 1, None, false, hints, 2, |i| {
            Ok(spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i))
        })
        .unwrap();
        let meta = index_metadata(&out);
        let model: Vec<&str> = meta["instrument_configuration_list"][0]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["accession"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(model, ["MS:1000122"], "{:#}", meta["instrument_configuration_list"]);
        let files = meta["file_description"]["source_files"].as_array().unwrap();
        let names: Vec<&str> = files.iter().map(|f| f["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["analysis.baf", "analysis.baf_idx", "analysis.baf_xtr"], "{:#}", meta["file_description"]);
        for f in files {
            let name = f["name"].as_str().unwrap();
            let sha = f["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["accession"] == "MS:1000569")
                .unwrap_or_else(|| panic!("{name} carries no SHA-1"));
            assert_eq!(sha["value"].as_str().unwrap(), crate::embed_aux::sha1_hex(&dot_d.join(name)).unwrap());
        }
        assert_eq!(meta["run"]["default_source_file_id"], "analysis.baf");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A converter-owned MZP CURIE — an `Unknown`-CV CURIE, as the vendored crate represents its
    /// provisional terms — must survive the archive writer → reader round trip as `MZP:1000006` on a
    /// selected ion, the archive must list the MZP vocabulary, and the mzML export must demote the
    /// term to a `userParam` rather than panic in mzdata's CURIE `Display`.
    #[test]
    fn mzp_curie_round_trips_through_archive_and_demotes_for_mzml() {
        use crate::bruker_native::{
            IM_WINDOW_LOWER_NAME, IM_WINDOW_UPPER_NAME, MZP_IM_WINDOW_LOWER, MZP_IM_WINDOW_UPPER,
        };
        use mzdata::params::{ControlledVocabulary, Unit};
        use mzdata::spectrum::{Precursor, SelectedIon};
        use mzpeak_prototyping::param::curie_to_string;
        use mzpeak_prototyping::writer::AbstractMzPeakWriter;
        use mzpeak_prototyping::MzPeakReader;

        let dir = std::env::temp_dir().join(format!("mzpc-mzp-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("band.mzpeak");
        let _ = std::fs::remove_file(&path);

        let mut spec = spec_from(&[100.0, 200.0, 300.0], &[1.0, 2.0, 3.0], 0);
        spec.description_mut().id = "frame=1".into();
        spec.description_mut().ms_level = 2;
        let mut ion = SelectedIon { mz: 500.5, ..Default::default() };
        ion.add_param(
            Param::builder()
                .name("inverse reduced ion mobility")
                .curie(mzdata::curie!(MS:1002815))
                .value(1.25)
                .unit(Unit::VoltSecondPerSquareCentimeter)
                .build(),
        );
        crate::bruker_native::add_isolation_mobility_band(&mut ion, 1.30, 1.20);
        spec.description_mut().precursor.push(Precursor { ions: vec![ion], ..Default::default() });

        let handle = std::fs::File::create(&path).unwrap();
        let builder = super::MzPeakWriterType::<std::fs::File>::builder()
            .sample_array_types_from_spectra(std::iter::once(spec.clone()));
        let mut writer = builder.build(handle, true);
        super::ensure_mzp_cv(&mut writer);
        super::ensure_mzp_cv(&mut writer); // idempotent
        let _ = super::fixup_run_metadata(&mut writer, &path);
        writer.write_spectrum(&spec).unwrap();
        // The vendored writer copies the run metadata (cv_list included) into the file index only
        // when it finalizes the chromatogram facet, so give it one — every lane writes a TIC anyway.
        let tic = super::synth_chromatogram(
            "TIC",
            Param::builder().name("total ion current chromatogram").curie(mzdata::curie!(MS:1000235)).build(),
            &[0.0, 1.0],
            &[6.0, 6.0],
        )
        .unwrap();
        writer.write_chromatogram(&tic).unwrap();
        let zip = writer.finish_parquet().unwrap();
        zip.finish().unwrap();

        // cv_list carries MZP exactly once.
        let index: serde_json::Value = {
            let f = std::fs::File::open(&path).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            let mut e = z.by_name("mzpeak_index.json").unwrap();
            let mut s = String::new();
            std::io::Read::read_to_string(&mut e, &mut s).unwrap();
            serde_json::from_str(&s).unwrap()
        };
        let cvs = index["metadata"]["cv_list"].as_array().unwrap();
        let mzp: Vec<_> = cvs.iter().filter(|c| c["id"] == "MZP").collect();
        assert_eq!(mzp.len(), 1, "cv_list: {cvs:?}");
        assert_eq!((mzp[0]["uri"].as_str(), mzp[0]["version"].as_str()), (Some(mzpeak_prototyping::param::MZP_CV_URI), Some(mzpeak_prototyping::param::MZP_CV_VERSION)));

        let mut r = MzPeakReader::new(&path).unwrap();
        let mut back = r.get_spectrum_by_index(0).expect("spectrum 0");
        {
            let ion = &back.precursor_iter().next().expect("precursor").ions[0];
            let ps = ion.params.as_ref().expect("ion params");
            let lo = ps.iter().find(|p| p.name == IM_WINDOW_LOWER_NAME).expect("lower");
            let hi = ps.iter().find(|p| p.name == IM_WINDOW_UPPER_NAME).expect("upper");
            assert_eq!(lo.curie(), Some(MZP_IM_WINDOW_LOWER));
            assert_eq!(hi.curie(), Some(MZP_IM_WINDOW_UPPER));
            assert_eq!(curie_to_string(&lo.curie().unwrap()), "MZP:1000006");
            assert_eq!(curie_to_string(&hi.curie().unwrap()), "MZP:1000007");
            assert_eq!(lo.value.to_f64().unwrap(), 1.20);
            assert_eq!(hi.value.to_f64().unwrap(), 1.30);
            assert_eq!(lo.unit, Unit::VoltSecondPerSquareCentimeter);
        }

        // Demotion: MZP params lose their CV binding, standard ones keep theirs.
        super::demote_mzp_params(back.description_mut());
        let ion = &back.precursor_iter().next().unwrap().ions[0];
        let ps = ion.params.as_ref().unwrap();
        let lo = ps.iter().find(|p| p.name == IM_WINDOW_LOWER_NAME).unwrap();
        assert!(lo.curie().is_none() && lo.accession.is_none() && lo.controlled_vocabulary.is_none());
        assert!(!ps.iter().any(|p| p.controlled_vocabulary == Some(ControlledVocabulary::Unknown)));
        // The reader re-materialises the ion_mobility_value column under PSI's canonical name.
        let im = ps.iter().find(|p| p.curie() == Some(mzdata::curie!(MS:1002815))).unwrap();
        assert_eq!(im.value.to_f64().unwrap(), 1.25);

        // And mzdata's mzML writer accepts the demoted spectrum (it panics on an Unknown CV).
        let mzml = dir.join("band.mzML");
        {
            let f = std::fs::File::create(&mzml).unwrap();
            let mut w = mzdata::io::mzml::MzMLWriter::new(f);
            w.set_spectrum_count(1);
            SpectrumWriter::write(&mut w, &back).unwrap();
            SpectrumWriter::close(&mut w).unwrap();
        }
        let xml = std::fs::read_to_string(&mzml).unwrap();
        assert!(xml.contains(&format!("<userParam type=\"xsd:double\" name=\"{IM_WINDOW_LOWER_NAME}\" value=\"1.2\"")), "{xml}");
        assert!(!xml.contains("MZP:"), "no MZP accession may leak into mzML");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Write `spec` through the mzML lanes' prologue (`fixup_mzml_run_metadata`) onto a writer that
    /// already holds `softwares` / `processings` and the run's `default` processing — what
    /// `copy_metadata_from` hands over — and read the file back.
    fn mzml_through_the_lane_prologue(
        name: &str,
        softwares: Vec<mzdata::meta::Software>,
        processings: Vec<mzdata::meta::DataProcessing>,
        default: Option<&str>,
        spec: &MultiLayerSpectrum,
    ) -> (super::mzml_meta::Mzml, String) {
        let dir = std::env::temp_dir().join(format!("mzpc-mzml-dp-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.mzML"));
        {
            let mut w = mzdata::io::mzml::MzMLWriter::new(std::fs::File::create(&path).unwrap());
            *w.softwares_mut() = softwares;
            *w.data_processings_mut() = processings;
            w.run_description_mut().unwrap().default_data_processing_id = default.map(str::to_string);
            let _ = super::fixup_mzml_run_metadata(&mut w, std::path::Path::new("run.d"), None);
            w.set_spectrum_count(1);
            SpectrumWriter::write(&mut w, spec).unwrap();
            SpectrumWriter::close(&mut w).unwrap();
        }
        let back = super::mzml_meta::read(&path);
        let xml = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (back, xml)
    }

    /// mzML 1.1 requires a non-empty `dataProcessingList` and a `defaultDataProcessingRef` on
    /// `spectrumList` and `chromatogramList`; through 0.16.0 an export of a raw file had neither
    /// (OpenMS 3.5: "Required attribute 'defaultDataProcessingRef' not present!"). The prologue all
    /// four mzML lanes share now puts this tool's `Conversion to mzML` step first, so it is the
    /// default of both lists: alone for a source without processing; after the methods of the
    /// processing a source names as its default — whichever entry that is, not the source's first
    /// — with the source's own entries kept after it; and under fresh ids where a source written by
    /// this tool already holds `mzpeak-convert` and the step.
    #[test]
    fn mzml_prologue_records_the_conversion_step_on_every_source() {
        use mzdata::meta::{DataProcessing, ProcessingMethod, Software};
        let version = env!("CARGO_PKG_VERSION");
        let step = |id: &str, software: &str, order: i8, accession: mzdata::params::CURIE| DataProcessing {
            id: id.to_string(),
            methods: vec![ProcessingMethod {
                order,
                software_reference: software.to_string(),
                params: vec![Param::builder().name("a step").curie(accession).build()],
            }],
        };
        let conversion = |id: &str, software: &str| step(id, software, 1, mzdata::curie!(MS:1000544));
        let refs = |m: &super::mzml_meta::Mzml, id: &str| -> Vec<(String, Option<i64>)> {
            let (_, methods) = m.data_processings.iter().find(|(i, _)| i == id).unwrap_or_else(|| panic!("no {id}"));
            methods.iter().map(|meth| (meth.software_ref.clone(), meth.order)).collect()
        };
        let spec = spec_from(&[100.0, 200.0], &[1.0, 2.0], 0);

        // Nothing from the source (a TDF, a Thermo file, every native reader): the step is the
        // only entry and the default of both lists.
        let (m, xml) = mzml_through_the_lane_prologue("empty", Vec::new(), Vec::new(), None, &spec);
        let ours = super::mzml_meta::assert_processing_contract(&m, "empty source");
        assert_eq!(ours, "mzpeak_convert_to_mzml");
        assert_eq!(m.data_processings.len(), 1);
        assert_eq!(m.softwares, vec![("mzpeak-convert".to_string(), version.to_string())]);
        assert_eq!(refs(&m, &ours), [("mzpeak-convert".to_string(), Some(1))]);
        assert_eq!(m.spectrum_list_default, Some(Some(ours.clone())));
        assert_eq!(m.chromatogram_list_default, Some(Some(ours)));
        assert!(xml.contains("name=\"conversion options\""), "the conversion options userParam");

        // A source naming its SECOND entry as the default (tiny.pwiz.1.1.mzML's shape): the step
        // extends that one, not the first, and leads; both source entries stay, in their order.
        let (pwiz, bruker) = (
            Software::new("pwiz".into(), "3.0".into(), vec![]),
            Software::new("CompassXtract".into(), "2.0".into(), vec![]),
        );
        let source = vec![step("CompassXtract_processing", "CompassXtract", 1, mzdata::curie!(MS:1000035)), step("pwiz_processing", "pwiz", 2, mzdata::curie!(MS:1000544))];
        let (m, _) = mzml_through_the_lane_prologue("sourced", vec![bruker, pwiz.clone()], source, Some("pwiz_processing"), &spec);
        let ours = super::mzml_meta::assert_processing_contract(&m, "source with processing");
        let ids: Vec<&str> = m.data_processings.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, [ours.as_str(), "CompassXtract_processing", "pwiz_processing"]);
        assert_eq!(m.spectrum_list_default, Some(Some(ours.clone())));
        assert_eq!(refs(&m, &ours), [("pwiz".to_string(), Some(2)), ("mzpeak-convert".to_string(), Some(3))]);
        // No default named: the first entry is the one extended.
        let (m, _) = mzml_through_the_lane_prologue("unnamed", vec![pwiz.clone()], vec![conversion("pwiz_conversion", "pwiz")], None, &spec);
        let ours = super::mzml_meta::assert_processing_contract(&m, "source naming no default");
        assert_eq!(refs(&m, &ours), [("pwiz".to_string(), Some(1)), ("mzpeak-convert".to_string(), Some(2))]);

        // A source written by this tool: another version's `mzpeak-convert` and this very step are
        // already there, so both ids are taken and the new entries get fresh ones; the chain grows.
        let older = Software::new("mzpeak-convert".into(), "0.0.1".into(), vec![]);
        let earlier = DataProcessing {
            id: "mzpeak_convert_to_mzml".into(),
            methods: [conversion("", "pwiz").methods, step("", "mzpeak-convert", 2, mzdata::curie!(MS:1000544)).methods].concat(),
        };
        let (m, _) = mzml_through_the_lane_prologue(
            "reexport",
            vec![pwiz.clone(), older],
            vec![earlier, conversion("pwiz_conversion", "pwiz")],
            Some("mzpeak_convert_to_mzml"),
            &spec,
        );
        let ours = super::mzml_meta::assert_processing_contract(&m, "re-export");
        assert_eq!(ours, "mzpeak_convert_to_mzml_2");
        assert!(m.softwares.contains(&("mzpeak-convert_2".to_string(), version.to_string())), "{:?}", m.softwares);
        assert_eq!(
            refs(&m, &ours),
            [("pwiz".to_string(), Some(1)), ("mzpeak-convert".to_string(), Some(2)), ("mzpeak-convert_2".to_string(), Some(3))]
        );

        // … and this version's own entry is reused, not repeated.
        let same = Software::new("mzpeak-convert".into(), version.into(), vec![]);
        let (m, _) = mzml_through_the_lane_prologue("same-version", vec![same], vec![], None, &spec);
        super::mzml_meta::assert_processing_contract(&m, "same version");
        assert_eq!(m.softwares.len(), 1, "{:?}", m.softwares);
    }

    /// The `conversion options` param keeps flags and reduces every path to its last component:
    /// `/` counts as a separator on every platform (Windows takes `C:/Users/…`), `--flag=path`
    /// keeps its flag, a trailing `..` does not bring the path back, and an argument that is not
    /// Unicode (a Latin-1 file name on Linux) is recorded lossily instead of aborting the run, as
    /// `std::env::args` did.
    #[test]
    fn conversion_options_keep_flags_and_file_names_only() {
        use std::ffi::OsString;
        let args = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            super::conversion_options(args(&["/home/alice/runs/a.d", "-o", "/scratch/alice/a.mzML", "--to", "mzml", "--rt=10,20"])),
            "a.d -o a.mzML --to mzml --rt=10,20"
        );
        assert_eq!(
            super::conversion_options(args(&["--output=/home/alice/eq.mzML", "../../x/in.mzML", "/home/alice/..", "-o/abs/att.mzML"])),
            "--output=eq.mzML in.mzML .. att.mzML"
        );
        assert_eq!(super::conversion_options(args(&["C:/Users/alice/run.wiff"])), "run.wiff");
        #[cfg(windows)]
        assert_eq!(super::conversion_options(args(&[r"C:\Users\alice\run.wiff", r"--output=C:\out\x.mzML"])), "run.wiff --output=x.mzML");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let latin1 = OsString::from_vec(b"/scratch/alice/lat\xe9n.d".to_vec());
            assert_eq!(super::conversion_options(vec![latin1, OsString::from("--force")]), "lat\u{FFFD}n.d --force");
        }
    }

    /// A diaPASEF window spectrum as mzdata's TDF reader spells it — `ion mobility lower limit` from
    /// the window's first scan, i.e. the LARGER 1/K0 (1.3674 over an upper 1.1931 on a real run),
    /// on timsrust's linear map — written by the `--to mzml` lane. Through 0.16.0 the lane wrote the
    /// pair as it came, and OpenSWATH's strict `lower < IM < upper` matched no precursor. It must
    /// come out ordered, on the ModelType-2 model the spectrum's mobility array uses — bit for bit
    /// the array values of the window's end scans — with the window band on the selected ion as
    /// `userParam`s, no MZP accession, and the scan's `window group` userParam after its cvParams
    /// (mzdata's reader puts it first, which the mzML schema forbids). Without a ModelType-2 row the
    /// values stay linear, and are still put in order.
    #[test]
    fn tdf_window_limits_leave_the_mzml_lane_ordered_on_the_vendor_model() {
        use mzdata::spectrum::{Precursor, SelectedIon};
        use timsrust::converters::{ConvertableDomain, Scan2ImConverter};
        // SBA415: nominal 1/K0 range 0.600..1.600 over 909 scans, and its ModelType-2 row (as in
        // `bruker_native::isolation_mobility_band_tests`).
        let linear = Scan2ImConverter::from_boundaries(0.600, 1.600, 909);
        let recal = crate::tims_mobility::TimsMobilityCalibration::new(
            1.0, 909.0, 211.45198604901222, 73.95258004355563, 32.72727272727273,
            0.00492817555366883, 131.11541877221117,
        );
        let (sb, se) = (100u32, 160u32);
        let mid = (sb + se) as f64 / 2.0;
        assert!(linear.convert(sb) > linear.convert(se), "the premise: mzdata's lower limit is the larger value");

        let im_param = |v: f64| {
            Param::builder()
                .name("inverse reduced ion mobility")
                .curie(mzdata::curie!(MS:1002815))
                .value(v)
                .unit(mzdata::params::Unit::VoltSecondPerSquareCentimeter)
                .build()
        };
        let mut spec = spec_from(&[400.0, 500.0], &[1.0, 2.0], 0);
        {
            let d = spec.description_mut();
            d.id = "merged=0 frame=2 startScan=100 endScan=160".into();
            d.ms_level = 2;
            d.add_param(Param::new_key_value("ion mobility lower limit", linear.convert(sb)));
            d.add_param(Param::new_key_value("ion mobility upper limit", linear.convert(se)));
            let mut ion = SelectedIon { mz: 500.0, ..Default::default() };
            ion.add_param(im_param(linear.convert(mid)));
            let mut prec = Precursor { ions: vec![ion], ..Default::default() };
            prec.isolation_window.target = 500.0;
            d.precursor.push(prec);
            // mzdata's order for a merged diaPASEF window: the window group first, then the 1/K0.
            if d.acquisition.scans.is_empty() {
                d.acquisition.scans.push(Default::default());
            }
            let scan = &mut d.acquisition.scans[0];
            scan.add_param(Param::new_key_value("window group", 3i64));
            scan.add_param(im_param(linear.convert(mid)));
        }

        for (label, recalibrate) in [("model", true), ("no ModelType-2 row", false)] {
            let remap = crate::bruker_native::TdfMobilityRemap::new(linear, recalibrate.then_some(recal));
            let mut s = spec.clone();
            super::tdf_mzml_description(&remap, s.description_mut());
            let (m, xml) = mzml_through_the_lane_prologue(&format!("tdf-{}", recalibrate), Vec::new(), Vec::new(), None, &s);
            super::mzml_meta::assert_processing_contract(&m, label);
            assert!(!xml.contains("MZP:"), "{label}: an MZP accession leaked into mzML");
            let back = &m.spectra[0];
            let (lo, hi) = (back.im_lower.unwrap(), back.im_upper.unwrap());
            // On the model: exactly what mzdata's reader writes into the arrays of the window's
            // last (scan end, exclusive) and first scans.
            let at = |scan: f64| if recalibrate { recal.one_over_k0_as_mzdata(scan) } else { linear.convert(scan) };
            assert!(lo <= hi, "{label}: written window limits {lo} > {hi}");
            assert_eq!((lo, hi), (at(se as f64), at(sb as f64)), "{label}: limits");
            assert_eq!((back.band_lower, back.band_upper), (Some(lo), Some(hi)), "{label}: band vs limits");
            let im = back.ion_mobility.unwrap();
            assert!((im - at(mid)).abs() < 1e-12, "{label}: selected-ion 1/K0 {im}");
            assert!(lo < im && im < hi, "{label}: OpenSWATH's strict test {lo} < {im} < {hi}");
            // The scan's own params: from `<scan>` to its `scanWindowList` (whose cvParams are
            // allowed after the scan's userParams).
            let scan_xml = &xml[xml.find("<scan>").or_else(|| xml.find("<scan ")).unwrap()..xml.find("</scan>").unwrap()];
            let scan_xml = &scan_xml[..scan_xml.find("<scanWindowList").unwrap_or(scan_xml.len())];
            let (cv, user) = (scan_xml.rfind("<cvParam").unwrap(), scan_xml.find("<userParam").unwrap());
            assert!(cv < user, "{label}: a cvParam after a userParam in <scan>: {scan_xml}");
        }
    }

    /// Latin-1 sniff + transcode: an ISO-8859-1 imzML header with a 0xE9 'é' high byte must sniff as
    /// iso-8859-1, decode to valid UTF-8 (é → U+00E9), and have its declaration rewritten to UTF-8.
    #[test]
    fn latin1_imzml_sniff_and_transcode() {
        // Synthetic Latin-1 imzML fragment: 0xE9 is 'é' in ISO-8859-1.
        let mut raw: Vec<u8> = Vec::new();
        raw.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n");
        raw.extend_from_slice(b"<mzML><cvParam name=\"Caf");
        raw.push(0xE9); // 'é'
        raw.extend_from_slice(b"\"/></mzML>");

        // Sniff: declared charset is the non-UTF-8 iso-8859-1.
        let enc = sniff_xml_encoding(&raw).expect("declaration present");
        assert_eq!(enc, "iso-8859-1");
        assert!(!super::is_utf8ish(&enc), "iso-8859-1 must trigger the transcode branch");

        // Decode: 0xE9 → U+00E9 'é', and the result is valid UTF-8.
        let utf8 = decode_single_byte(&raw, &enc);
        assert!(utf8.contains("Caf\u{00E9}"), "0xE9 must decode to 'é'");
        // (a String is UTF-8 by construction; assert the bytes round-trip cleanly.)
        assert!(std::str::from_utf8(utf8.as_bytes()).is_ok());

        // Rewrite: the declaration now says UTF-8 (self-consistent), old charset gone.
        let fixed = rewrite_encoding_decl_to_utf8(&utf8);
        assert!(fixed.contains("encoding=\"UTF-8\""), "declaration must be rewritten: {fixed}");
        assert!(!fixed.to_ascii_lowercase().contains("iso-8859-1"));
    }

    /// UTF-8 / no-declaration inputs must NOT trigger transcoding (zero overhead for the common case).
    #[test]
    fn utf8_inputs_are_left_untouched() {
        let utf8_decl = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><mzML/>";
        let enc = sniff_xml_encoding(utf8_decl).expect("declaration present");
        assert!(super::is_utf8ish(&enc), "utf-8 must be left untouched");

        // No declaration at all → no charset → no transcode.
        assert!(sniff_xml_encoding(b"<mzML>plain ascii</mzML>").is_none());

        // ASCII declaration is also a pass-through.
        let ascii = b"<?xml version='1.0' encoding='US-ASCII'?><mzML/>";
        assert!(super::is_utf8ish(&sniff_xml_encoding(ascii).unwrap()));
    }

    /// windows-1252 0x80 → U+20AC (Euro), proving the 0x80–0x9F block uses the cp1252 table while
    /// the 0xA0–0xFF tail stays latin1-identity.
    #[test]
    fn windows_1252_high_block() {
        let raw = [0x80u8, 0xE9]; // € then é
        let out = decode_single_byte(&raw, "windows-1252");
        assert_eq!(out, "\u{20AC}\u{00E9}");
        // Same bytes under latin1: 0x80 is a C1 control (identity), 0xE9 is é.
        let lat = decode_single_byte(&raw, "iso-8859-1");
        assert_eq!(lat, "\u{0080}\u{00E9}");
    }

    /// The backward scan for `<chromatogramList count>` reads 1 MiB chunks from the end: a tag the
    /// chunk boundary cuts in two must still be found, and a list-less file must end the scan.
    #[test]
    fn declared_chromatogram_count_across_a_chunk_boundary() {
        let dir = std::env::temp_dir().join(format!("mzpc-chromcount-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.mzML");
        let tag = br#"<chromatogramList count="7">"#;
        // The first chunk starts 1 MiB before the end and the tag starts `k` bytes before that:
        // 0 = wholly inside the first chunk, 1..=16 = cut in two, 17 = wholly before it.
        for k in [0usize, 1, 8, 16, 17] {
            let mut doc = vec![b' '; 100];
            doc.extend_from_slice(tag);
            doc.resize(100 + k + (1 << 20), b' ');
            std::fs::write(&path, &doc).unwrap();
            assert_eq!(super::declared_chromatogram_count(&path), Some(7), "tag {k} bytes before the boundary");
        }
        std::fs::write(&path, vec![b' '; (2 << 20) + 5]).unwrap();
        assert_eq!(super::declared_chromatogram_count(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// …and the scan ends at `</spectrumList>`, which the list must follow, instead of reading a
    /// list-less file back to its first byte. A decoy tag 2 MiB before the end of the spectra is what
    /// a scan that went on would find.
    #[test]
    fn declared_chromatogram_count_stops_at_the_end_of_the_spectra() {
        let dir = std::env::temp_dir().join(format!("mzpc-chromcount-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.mzML");
        let mut doc = br#"<chromatogramList count="7">"#.to_vec();
        doc.resize(2 << 20, b' ');
        doc.extend_from_slice(b"</spectrumList>");
        std::fs::write(&path, [doc.as_slice(), b"</run></mzML>"].concat()).unwrap();
        assert_eq!(super::declared_chromatogram_count(&path), None, "the decoy before the spectra's end was read");
        // The real list, in the same chunk as the end of the spectra, is still found.
        std::fs::write(&path, [doc.as_slice(), br#"<chromatogramList count="3"></chromatogramList></run></mzML>"#].concat()).unwrap();
        assert_eq!(super::declared_chromatogram_count(&path), Some(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// mzML ids are unique only within their own list, so a spectrum and a chromatogram may share
    /// one. With a single map for both, the spectrum's index entry was pointed at the chromatogram
    /// and a Latin-1 input read no spectra ("source declares 4 spectra but only 0 were read").
    #[test]
    fn rebuilt_index_resolves_each_section_against_its_own_list() {
        let body = r#"<mzML><run><spectrumList count="1"><spectrum index="0" id="x"></spectrum></spectrumList><chromatogramList count="1"><chromatogram index="0" id="x"></chromatogram></chromatogramList></run></mzML>"#;
        let doc = format!(
            r#"<indexedmzML>{body}<indexList count="2"><index name="spectrum"><offset idRef="x">1</offset></index><index name="chromatogram"><offset idRef="x">2</offset><offset idRef="gone">3</offset></index></indexList><indexListOffset>4</indexListOffset></indexedmzML>"#
        );
        let out = super::rebuild_mzml_index(&doc).unwrap();
        let (spectrum, chromatogram) = (out.find("<spectrum ").unwrap(), out.find("<chromatogram ").unwrap());
        assert!(out.contains(&format!(r#"<index name="spectrum"><offset idRef="x">{spectrum}<"#)), "{out}");
        assert!(out.contains(&format!(r#"<index name="chromatogram"><offset idRef="x">{chromatogram}<"#)), "{out}");
        assert!(out.contains(r#"<offset idRef="gone">3<"#), "an unresolvable id keeps its value: {out}");
        assert!(out.contains(&format!("<indexListOffset>{}<", out.find("<indexList ").unwrap())), "{out}");
    }

    /// msconvert's working directory sits beside the user's output, and a release-build panic
    /// aborts without running `Drop`: the panic hook's sweep has to take it, contents and all.
    #[test]
    fn msconvert_dir_is_swept_by_the_panic_hook() {
        let parent = scratch("msconvert-sweep");
        let tmp = super::msconvert_dir(&parent).unwrap();
        fs::write(&tmp.file, b"half an mzML").unwrap();
        // What the hook runs; this thread's entries only, as under `panic = "unwind"`.
        super::sweep_tmp_in_flight(false);
        assert!(!tmp.dir.exists(), "{} survived the sweep", tmp.dir.display());
        drop(tmp);
        let _ = fs::remove_dir_all(&parent);
    }

    /// Only that directory goes with its contents. A directory standing at a tmp FILE path (a user's
    /// `out.mzpeak.tmp/`) survives both the guard's drop and the sweep: neither created it.
    #[test]
    fn tmp_guard_leaves_a_directory_at_its_path_alone() {
        let dir = scratch("tmpguard-dir");
        let occupant = dir.join("out.mzpeak.tmp").join("user-file.txt");
        let tmp = occupant.parent().unwrap();
        fs::create_dir_all(tmp).unwrap();
        fs::write(&occupant, b"keep").unwrap();
        drop(super::TmpGuard::new(tmp));
        assert!(occupant.is_file(), "the guard's drop removed a directory it did not create");
        std::mem::forget(super::TmpGuard::new(tmp));
        super::sweep_tmp_in_flight(false);
        assert!(occupant.is_file(), "the sweep removed a directory it did not create");
        let _ = fs::remove_dir_all(&dir);
    }

    /// PER-SPECTRUM routing: a spectrum entirely on the grid → the grid values with the model
    /// attached (Gridded); a spectrum with any off-lattice point → exact f64 m/z (F64). Both in one run.
    #[test]
    fn tof_grid_routes_per_spectrum() {
        // Coarse-enough step that the half-step quantization at low m/z exceeds PPM_TOL, so a genuinely
        // off-lattice spectrum has points beyond tolerance and must route F64 (at a very fine grid the
        // 5 ppm tolerance would snap any m/z onto a node, which is correct but wouldn't test routing).
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };

        // on-lattice spectrum: build from exact grid points → must route Gridded.
        let on: Vec<f64> = (200_000i32..200_400).map(|k| grid.mz(k)).collect();
        let on_int = vec![1.0f32; on.len()];
        match tof_grid_spectrum(&spec_from(&on, &on_int, 0), &grid).unwrap() {
            TofRoute::Gridded(s) => {
                // The representation is the source's (Profile here), not a routing instruction (M6).
                assert_eq!(s.signal_continuity(), mzdata::spectrum::SignalContinuity::Profile);
                // the gridded spectrum carries the grid values as m/z with the MS:1003825 model on the array
                let arrays = s.arrays.as_ref().unwrap();
                assert!(arrays.get(&ArrayType::nonstandard("tof_index")).is_none());
                let mz_da = arrays.get(&ArrayType::MZArray).expect("m/z array");
                assert!(mz_da.params().iter().any(|p| p.curie() == Some(mzdata::curie!(MS:1003825))), "model param");
                assert_eq!(mz_da.to_f64().unwrap().as_ref(), on.as_slice(), "grid values, exactly");
                // No blanket MS:1000294 on the routed spectrum (M33): the writer must be free to
                // infer MS:1000579/580 from ms_level, which it does only when nothing shadows it.
                assert!(
                    !s.params().iter().any(|p| p.curie() == Some(mzdata::curie!(MS:1000294))),
                    "the generic parent term must not be added by the grid route"
                );
            }
            TofRoute::F64(_) => panic!("on-lattice spectrum should grid"),
        }

        // off-lattice spectrum: arbitrary m/z not on the lattice → must route F64 with EXACT m/z.
        let off: Vec<f64> = (0..50).map(|i| 137.0 + 0.131 * i as f64 + 0.017 * (i as f64).sin()).collect();
        let off_int = vec![2.0f32; off.len()];
        match tof_grid_spectrum(&spec_from(&off, &off_int, 1), &grid).unwrap() {
            TofRoute::F64(s) => {
                assert_eq!(s.signal_continuity(), mzdata::spectrum::SignalContinuity::Profile);
                // exact f64 m/z preserved bit-for-bit
                let back = s.arrays.as_ref().unwrap().mzs().unwrap();
                assert_eq!(back.as_ref(), off.as_slice());
            }
            TofRoute::Gridded(_) => panic!("off-lattice spectrum must keep f64 m/z"),
        }
    }

    /// M6: the grid route never rewrites `signal_continuity`. A CENTROID source stays Centroid on
    /// both routes (gridded → `spectra_peaks` with `tof_index`; off-grid → `spectra_peaks` with its
    /// f64 `mz`), exactly as a Profile source stays Profile above — so `number_of_peaks` /
    /// `number_of_data_points` describe what the source said, not which facet the writer chose.
    #[test]
    fn tof_grid_keeps_the_source_representation() {
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };
        let centroid = |mzs: &[f64], ints: &[f32], ix: usize| {
            let mut s = spec_from(mzs, ints, ix);
            s.description_mut().signal_continuity = mzdata::spectrum::SignalContinuity::Centroid;
            s
        };
        let on: Vec<f64> = (200_000i32..200_050).map(|k| grid.mz(k)).collect();
        let TofRoute::Gridded(s) = tof_grid_spectrum(&centroid(&on, &vec![1.0; 50], 0), &grid).unwrap() else {
            panic!("on-lattice spectrum should grid")
        };
        assert_eq!(s.signal_continuity(), mzdata::spectrum::SignalContinuity::Centroid);
        let off: Vec<f64> = (0..20).map(|i| 137.0 + 0.131 * i as f64 + 0.017 * (i as f64).sin()).collect();
        let TofRoute::F64(s) = tof_grid_spectrum(&centroid(&off, &vec![1.0; 20], 1), &grid).unwrap() else {
            panic!("off-lattice spectrum must keep f64 m/z")
        };
        assert_eq!(s.signal_continuity(), mzdata::spectrum::SignalContinuity::Centroid);
    }

    /// TASK 1 (B.3): a gridded TOF spectrum must carry the observed-m/z CV terms (MS:1000528 lowest,
    /// MS:1000527 highest) computed from the source f64 m/z, so the viewer doesn't show "m/z 0–0".
    #[test]
    fn gridded_spectrum_carries_observed_mz_range() {
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };
        let on: Vec<f64> = (200_000i32..200_400).map(|k| grid.mz(k)).collect();
        let mut on_int = vec![1.0f32; on.len()];
        on_int[7] = 5.0; // an unambiguous base peak
        let (want_lo, want_hi) = (on[0], on[on.len() - 1]);
        let want_tic = (on.len() - 1) as f64 + 5.0;
        match tof_grid_spectrum(&spec_from(&on, &on_int, 0), &grid).unwrap() {
            TofRoute::Gridded(s) => {
                let lo = s
                    .description()
                    .params()
                    .iter()
                    .find(|p| p.curie() == Some(mzdata::curie!(MS:1000528)))
                    .expect("lowest observed m/z (MS:1000528) present");
                let hi = s
                    .description()
                    .params()
                    .iter()
                    .find(|p| p.curie() == Some(mzdata::curie!(MS:1000527)))
                    .expect("highest observed m/z (MS:1000527) present");
                let lo_v = lo.to_f64().unwrap();
                let hi_v = hi.to_f64().unwrap();
                assert!((lo_v - want_lo).abs() < 1e-6, "lo {lo_v} vs {want_lo}");
                assert!((hi_v - want_hi).abs() < 1e-6, "hi {hi_v} vs {want_hi}");
                assert!(lo_v > 0.0 && hi_v > lo_v, "observed m/z must be a non-zero range");
                // The gridded spectrum's arrays carry NO m/z, so mzdata derives tic = 0 and base
                // peak (0, 0) from them: the summary MUST be stated explicitly on the description
                // or the archive ships zeros (13,200/13,200 spectra on a published Shimadzu run).
                let tic = param_value(&s, mzdata::curie!(MS:1000285))
                    .expect("total ion current (MS:1000285) present");
                assert!((tic - want_tic).abs() < 1e-6, "tic {tic} vs {want_tic}");
                let bp_mz = param_value(&s, mzdata::curie!(MS:1000504))
                    .expect("base peak m/z (MS:1000504) present");
                let bp_int = param_value(&s, mzdata::curie!(MS:1000505))
                    .expect("base peak intensity (MS:1000505) present");
                assert!((bp_mz - on[7]).abs() < 1e-9, "base peak m/z {bp_mz} vs {}", on[7]);
                assert_eq!(bp_int, 5.0);
            }
            TofRoute::F64(_) => panic!("on-lattice spectrum should grid"),
        }
    }

    /// TASK A: the SYNTHESIZED base-peak chromatogram must not be dead on the grid lanes, and it
    /// must carry the SAME numbers as the per-spectrum summary columns of the same archive.
    ///
    /// The old `Ms1Chroms::observe` asked mzdata for `peaks.base_peak()`, which needs an m/z array;
    /// a 0.13 gridded spectrum had none, so mzdata returned `(0, 0)` and every point of the BPC was
    /// zero (timsTOF 2485: max 0 across all 400 points; SciEX Sample002: zero on 2,371 of 2,372)
    /// while the `base_peak_intensity` COLUMN beside it was right. This asserts both halves:
    /// non-zero, and equal to the column (which the chunk-grid route still sets explicitly).
    #[test]
    fn gridded_chromatogram_matches_the_spectrum_summary_columns() {
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };
        let on: Vec<f64> = (200_000i32..200_400).map(|k| grid.mz(k)).collect();
        let mut on_int = vec![1.0f32; on.len()];
        on_int[7] = 5.0;
        let TofRoute::Gridded(mut s) =
            tof_grid_spectrum(&spec_from(&on, &on_int, 0), &grid).unwrap()
        else {
            panic!("on-lattice spectrum should grid")
        };
        s.description_mut().ms_level = 1;

        // What the WRITER puts in the metadata row (the explicit terms the grid route set).
        let col_tic = param_value(&s, mzdata::curie!(MS:1000285)).expect("MS:1000285 present");
        let col_bp = param_value(&s, mzdata::curie!(MS:1000505)).expect("MS:1000505 present");

        let mut ms1 = super::Ms1Chroms::default();
        ms1.observe(&s);
        assert_eq!(ms1.bpc.len(), 1);
        assert!(ms1.bpc[0] > 0.0, "the synthesized BPC must not be dead on a grid lane");
        assert_eq!(ms1.bpc[0], col_bp, "BPC must equal the base_peak_intensity column");
        assert_eq!(ms1.tic[0], col_tic, "TIC must equal the total_ion_current column");
        assert_eq!(ms1.bpc[0], 5.0);
        assert_eq!(ms1.tic[0], 399.0 + 5.0);
    }

    /// The Shimadzu model term comes from the vocabulary, not from a constant: until 0.16.0 every
    /// `.lcd` was written MS:1002998 (the LCMS-9030) whatever its model.
    #[test]
    fn shimadzu_model_resolves_against_the_psi_ms_vocabulary() {
        let term = |model: &str| {
            let p = super::shimadzu_model_term(model);
            (p.curie().map(|c| c.to_string()), p.name.clone(), p.value.to_string())
        };
        let known = |acc: &str, name: &str| (Some(acc.to_string()), name.to_string(), String::new());
        assert_eq!(term("LCMS-9030"), known("MS:1002998", "LCMS-9030"));
        // What the file's system configuration states on the corpus 9030s, and the case of it.
        assert_eq!(term("LCMS-9030 wo PDA"), known("MS:1002998", "LCMS-9030"));
        assert_eq!(term("lcms-9050"), known("MS:1003568", "LCMS-9050"));
        // The longest name wins, and a prefix must end at a word: 8030 Plus, not 8030; 2010EV, not 2010.
        assert_eq!(term("LCMS-8030 Plus"), known("MS:1003486", "LCMS-8030 Plus"));
        assert_eq!(term("LCMS-2010EV"), known("MS:1000605", "LCMS-2010EV"));
        // Not in the vocabulary (a digit continues the name; the operator's system name): the family
        // term, carrying what the file states.
        let family = |value: &str| (Some("MS:1000124".to_string()), "Shimadzu instrument model".to_string(), value.to_string());
        assert_eq!(term("LCMS-90300"), family("LCMS-90300"));
        assert_eq!(term("neo-ms"), family("neo-ms"));
    }

    /// The coarse `Mass` read is declared whatever the lattice does: under `--layout point`,
    /// `--no-mz-lattice` or a profile-only run the glue still reads it.
    #[test]
    fn shimadzu_coarse_mz_is_declared_without_the_lattice() {
        let t = super::shimadzu_mz_transformations;
        assert_eq!(t(false, true), ["shimadzu:coarse-mz"]);
        assert_eq!(t(true, true), [super::GRID_FIT_TRANSFORMATION, "shimadzu:coarse-mz"]);
        assert_eq!(t(true, false), [super::GRID_FIT_TRANSFORMATION]);
        assert!(t(false, false).is_empty());
    }

    /// A DUAL scan (gridded profile in the data facet + a centroid `PeakSet` alongside) states a
    /// summary of the PROFILE trace. The chromatograms must state the same thing: `spec.peaks()`
    /// prefers the centroid list, which is how `Blind_P1_pos_012` shipped spectrum 0 with column
    /// TIC 13,220 / base 834 next to chromatogram TIC 12,877 / BPC 2,844.
    #[test]
    fn dual_facet_chromatogram_follows_the_profile_not_the_peak_list() {
        let (c0, c1) = (14.0f64, 1.0e-4f64);
        let mz: Vec<f64> = (0..80i32).map(|k| { let r = c0 + c1 * k as f64; r * r }).collect();
        let mut inten = vec![0.0f32; mz.len()];
        for v in inten.iter_mut().take(70).skip(10) {
            *v = 100.0;
        }
        inten[42] = 900.0;
        let mut spec = spec_from(&mz, &inten, 0);
        spec.description_mut().ms_level = 1;
        spec.peaks = Some(mzpeaks::PeakSet::new(vec![
            CentroidPeak::new(mz[20], 10.0, 0),
            CentroidPeak::new(mz[42], 20.0, 1),
        ]));
        let (out, routed, _) = super::shimadzu_grid_route(spec, c1);
        assert_eq!(routed, Some(true));

        let mut ms1 = super::Ms1Chroms::default();
        ms1.observe(&out);
        assert_eq!(ms1.tic[0], 59.0 * 100.0 + 900.0, "TIC is the profile sum, not the centroid 30");
        assert_eq!(ms1.bpc[0], 900.0, "BPC is the profile base peak, not the centroid 20");
        assert_eq!(ms1.tic[0], param_value(&out, mzdata::curie!(MS:1000285)).unwrap());
        assert_eq!(ms1.bpc[0], param_value(&out, mzdata::curie!(MS:1000505)).unwrap());
    }

    /// The param fallback fires for "signal on a non-m/z axis", NOT for "no derived summary". A
    /// genuinely EMPTY spectrum still carries MS:1000285/504/505 in an mzML header; reading them
    /// would stamp a measurement on a row the writer stores as zero/null.
    #[test]
    fn empty_spectrum_chromatogram_point_is_zero_not_the_header_params() {
        let mut s = spec_from(&[], &[], 0);
        s.description_mut().ms_level = 1;
        super::set_spectrum_summary_params(s.description_mut(), 12345.0, Some((500.0, 678.0)));
        let mut ms1 = super::Ms1Chroms::default();
        ms1.observe(&s);
        assert_eq!(ms1.tic[0], 0.0, "an empty spectrum contributes 0 to the TIC chromatogram");
        assert_eq!(ms1.bpc[0], 0.0, "an empty spectrum has no base peak");
    }

    /// An ORDINARY (non-grid) spectrum keeps deriving its chromatogram point from the arrays, so a
    /// source-stated summary that disagrees with its own data cannot leak into the chromatogram —
    /// the writer derives that row from the arrays too.
    #[test]
    fn ungridded_chromatogram_point_comes_from_the_arrays() {
        let mz = [100.0f64, 200.0, 300.0];
        let inten = [1.0f32, 7.0, 2.0];
        let mut s = spec_from(&mz, &inten, 0);
        s.description_mut().ms_level = 1;
        // A source that lies about itself (SCIEX `swath.api-sample-centroid.mzML` does exactly this).
        super::set_spectrum_summary_params(s.description_mut(), 1_184_903.0, Some((444.0, 999.0)));
        let mut ms1 = super::Ms1Chroms::default();
        ms1.observe(&s);
        assert_eq!(ms1.tic[0], 10.0);
        assert_eq!(ms1.bpc[0], 7.0);
    }

    /// TASK C: the grid summary must name the RECONSTRUCTED coordinates, not the source f64 the
    /// fit consumed. Reproduced on the published `…_MRM_03.mzpeak` (spectrum 7313: column
    /// `base_peak_mz = 519.1402875577935`, stored `tof_index` reconstructs to `519.1426532537401`,
    /// 4.6 ppm apart), so the archive named an m/z none of its own points sits at.
    #[test]
    fn gridded_summary_states_the_reconstructed_mz_not_the_source() {
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };
        // Source m/z pulled ~2 ppm off the lattice: still INSIDE `ppm_tol()` (5 ppm), so every
        // point grids — and the source and reconstructed coordinates genuinely differ.
        let ks: Vec<i32> = (200_000..200_050).collect();
        let src: Vec<f64> = ks.iter().map(|&k| grid.mz(k) * (1.0 + 2.0e-6)).collect();
        let mut inten = vec![1.0f32; src.len()];
        inten[7] = 5.0;
        let TofRoute::Gridded(s) =
            tof_grid_spectrum(&spec_from(&src, &inten, 0), &grid).unwrap()
        else {
            panic!("a 2 ppm perturbation is inside the tolerance and must still grid")
        };
        let bp_mz = param_value(&s, mzdata::curie!(MS:1000504)).expect("MS:1000504 present");
        let want = grid.mz(ks[7]);
        assert!(
            (bp_mz - want).abs() < 1e-9,
            "base peak m/z {bp_mz} must be the reconstructed {want}, not the source {}",
            src[7]
        );
        assert!(
            (bp_mz - src[7]).abs() > 1e-6,
            "the test is vacuous unless source and reconstruction actually differ"
        );
        let lo = param_value(&s, mzdata::curie!(MS:1000528)).expect("MS:1000528 present");
        let hi = param_value(&s, mzdata::curie!(MS:1000527)).expect("MS:1000527 present");
        assert!((lo - grid.mz(ks[0])).abs() < 1e-9, "lo {lo} must be reconstructed");
        assert!((hi - grid.mz(ks[ks.len() - 1])).abs() < 1e-9, "hi {hi} must be reconstructed");
    }

    /// Read one CV term's numeric value off a spectrum description.
    fn param_value(
        s: &MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak>,
        c: mzdata::params::CURIE,
    ) -> Option<f64> {
        s.description()
            .params()
            .iter()
            .find(|p| p.curie() == Some(c))
            .and_then(|p| p.to_f64().ok())
    }

    /// REGRESSION: unequal m/z / intensity arrays must be a HARD ERROR, never a silent truncation.
    ///
    /// Every grid route decoded the two arrays separately and then walked them with `zip`, which
    /// stops at the shorter one and reports success — so a source handing back 2 m/z and 1
    /// intensity produced a valid one-point archive with the second point simply gone, and the
    /// reverse dropped an intensity. Nothing downstream could see it: the stored arrays agree with
    /// each other and with the summary computed from them. The vendor shims clamp to `Math.Min` one
    /// layer out, which is the hostile-response path this guards.
    #[test]
    fn misaligned_mz_and_intensity_arrays_are_refused() {
        // Equal lengths — including the empty spectrum — are fine.
        assert!(require_aligned_arrays("test", 0, 0, 0).is_ok());
        assert!(require_aligned_arrays("test", 0, 7, 7).is_ok());

        // One extra m/z: the old `zip` silently dropped it.
        let err = require_aligned_arrays("TOF-grid", 42, 2, 1).unwrap_err().to_string();
        assert!(err.contains("spectrum 42"), "the failing spectrum must be named: {err}");
        assert!(err.contains('2') && err.contains('1'), "both lengths must be stated: {err}");
        assert!(
            err.contains("Refusing"),
            "the message must say the conversion stops, not that it worked: {err}"
        );

        // And the mirror case — one extra intensity — is equally refused.
        assert!(require_aligned_arrays("SCIEX grid", 0, 1, 2).is_err());
    }

    /// REGRESSION (the Shimadzu profile grid lane). Through 0.13 `shimadzu_grid_route` replaced the
    /// f64 m/z with `tof_index`, and mzdata folded an m/z-less array map to tic = 0 / base peak
    /// (0, 0) / "m/z 0–0", so every gridded spectrum of a published Shimadzu archive shipped zeros
    /// while the peak data itself was intact. The route states the summary explicitly — and it must
    /// describe the SIGNAL SPAN it actually stores, not the zero-padded source array. Since the chunk
    /// grid the route emits the grid values as f64 m/z with the `MS:1003825` model on the array.
    #[test]
    fn shimadzu_grid_route_summarizes_the_points_it_stores() {
        let (c0, c1) = (14.0f64, 1.0e-4f64);
        let mz: Vec<f64> = (0..80i32)
            .map(|k| {
                let r = c0 + c1 * k as f64;
                r * r
            })
            .collect();
        // Zero-intensity pad at the scan-window bounds (indices 0..10 and 70..80) plus 60 points of
        // signal, one of which is the base peak. The route trims to the span before fitting.
        let mut inten = vec![0.0f32; mz.len()];
        for v in inten.iter_mut().take(70).skip(10) {
            *v = 100.0;
        }
        inten[42] = 900.0;

        let (out, routed, trimmed) = super::shimadzu_grid_route(spec_from(&mz, &inten, 0), c1);
        assert_eq!(routed, Some(true), "an on-grid profile spectrum must route to the grid");
        assert!(trimmed, "the zero pad at both bounds was left out");
        // Signal up to both bounds: gridded, and nothing to trim.
        let (_, routed_unpadded, trimmed_unpadded) =
            super::shimadzu_grid_route(spec_from(&mz[10..70], &inten[10..70], 1), c1);
        assert_eq!((routed_unpadded, trimmed_unpadded), (Some(true), false));

        // The m/z array holds the grid values (the span only) and carries the sqrt model.
        let arrays = out.arrays.as_ref().expect("gridded spectrum keeps arrays");
        assert!(arrays.get(&ArrayType::nonstandard("tof_index")).is_none(), "no point-layout axis");
        let mz_da = arrays.get(&ArrayType::MZArray).expect("the grid route keeps an m/z array");
        assert_eq!(mz_da.data_len().unwrap(), 60, "only the signal span is stored");
        let model = mz_da.params().iter().find(|p| p.curie() == Some(mzdata::curie!(MS:1003825))).expect("MS:1003825 model on the m/z array");
        let mzdata::params::Value::List(v) = &model.value else { panic!("model value is a list: {model:?}") };
        assert_eq!(v.len(), 3, "[c0, c1, scale]");
        assert!((v[1].to_f64().unwrap() - c1).abs() < 1e-12 * c1, "c1 {:?}", v[1]);
        assert_eq!(v[2].to_f64().unwrap(), 1.0);
        assert_eq!(
            arrays.get(&ArrayType::IntensityArray).unwrap().data_len().unwrap(),
            60,
            "only the signal span is stored"
        );

        let want_tic = 59.0 * 100.0 + 900.0;
        let tic = param_value(&out, mzdata::curie!(MS:1000285)).expect("MS:1000285 present");
        assert!((tic - want_tic).abs() < 1e-6, "tic {tic} vs {want_tic}");
        let bp_mz = param_value(&out, mzdata::curie!(MS:1000504)).expect("MS:1000504 present");
        let bp_int = param_value(&out, mzdata::curie!(MS:1000505)).expect("MS:1000505 present");
        assert!((bp_mz - mz[42]).abs() < 1e-9, "base peak m/z {bp_mz} vs {}", mz[42]);
        assert_eq!(bp_int, 900.0);
        // Observed range = the stored span, NOT the padded source array.
        let lo = param_value(&out, mzdata::curie!(MS:1000528)).expect("MS:1000528 present");
        let hi = param_value(&out, mzdata::curie!(MS:1000527)).expect("MS:1000527 present");
        assert!((lo - mz[10]).abs() < 1e-9, "lo {lo} vs {}", mz[10]);
        assert!((hi - mz[69]).abs() < 1e-9, "hi {hi} vs {}", mz[69]);
    }

    /// The shape that actually ships in the published `.lcd` archives: a DUAL scan, whose profile
    /// trace occupies the data facet while a centroid `PeakSet` rides alongside it as the peak
    /// facet. The route must keep the peak set (it is a facet of the archive) AND state a summary
    /// of the PROFILE span — the points it writes to `spectra_data` — not of the centroid list.
    /// That is the same value the writer derives for this file with `--tof-grid` off, which is what
    /// keeps the two lanes describing the same file identically.
    #[test]
    fn shimadzu_grid_route_keeps_the_peak_set_and_summarizes_the_profile() {
        let (c0, c1) = (14.0f64, 1.0e-4f64);
        let mz: Vec<f64> = (0..80i32)
            .map(|k| {
                let r = c0 + c1 * k as f64;
                r * r
            })
            .collect();
        let mut inten = vec![0.0f32; mz.len()];
        for v in inten.iter_mut().take(70).skip(10) {
            *v = 100.0;
        }
        inten[42] = 900.0;

        let mut spec = spec_from(&mz, &inten, 0);
        // A centroid list that sums to something DIFFERENT from the profile (as on the real file:
        // 12,877 vs 13,220), so the assertion below can tell the two apart.
        spec.peaks = Some(mzpeaks::PeakSet::new(vec![
            CentroidPeak::new(mz[20], 10.0, 0),
            CentroidPeak::new(mz[42], 20.0, 1),
        ]));

        let (out, routed, _) = super::shimadzu_grid_route(spec, c1);
        assert_eq!(routed, Some(true));
        assert_eq!(
            out.peaks.as_ref().map(|p| p.len()),
            Some(2),
            "the centroid facet must survive the grid route"
        );

        let want_tic = 59.0 * 100.0 + 900.0;
        let tic = param_value(&out, mzdata::curie!(MS:1000285)).expect("MS:1000285 present");
        assert!(
            (tic - want_tic).abs() < 1e-6,
            "TIC {tic} must be the profile span sum {want_tic}, not the centroid sum 30"
        );
        let bp_int = param_value(&out, mzdata::curie!(MS:1000505)).expect("MS:1000505 present");
        assert_eq!(bp_int, 900.0, "the base peak is the profile's, not the centroid list's");
    }

    /// A spectrum with no positive intensity has no base peak: TIC 0 is the truth, but MS:1000504 /
    /// MS:1000505 must stay ABSENT rather than claiming a peak at m/z 0.
    #[test]
    fn all_zero_gridded_spectrum_gets_tic_zero_and_no_base_peak() {
        let grid = tof_grid::TofGrid { c0: 14.0, c1: 1.0e-4 };
        let on: Vec<f64> = (200_000i32..200_100).map(|k| grid.mz(k)).collect();
        let on_int = vec![0.0f32; on.len()];
        match tof_grid_spectrum(&spec_from(&on, &on_int, 0), &grid).unwrap() {
            TofRoute::Gridded(s) => {
                let tic = param_value(&s, mzdata::curie!(MS:1000285)).expect("MS:1000285 present");
                assert_eq!(tic, 0.0, "an all-zero spectrum's TIC is legitimately 0");
                assert!(
                    param_value(&s, mzdata::curie!(MS:1000504)).is_none(),
                    "no base peak m/z may be fabricated"
                );
                assert!(
                    param_value(&s, mzdata::curie!(MS:1000505)).is_none(),
                    "no base peak intensity may be fabricated"
                );
            }
            TofRoute::F64(_) => panic!("on-lattice spectrum should grid"),
        }
    }

    /// Ties in intensity resolve to the LOWEST m/z — the ims lanes emit points grouped by mobility
    /// scan, so "first wins" is not the same thing as "lowest m/z".
    #[test]
    fn summary_base_peak_ties_resolve_to_lowest_mz() {
        let mzs = [300.0f64, 100.0, 200.0];
        let intens = [7.0f32, 7.0, 1.0];
        let (tic, base) = super::summarize_points(intens.iter().copied(), |i| mzs[i]);
        assert_eq!(tic, 15.0);
        assert_eq!(base, Some((100.0, 7.0)));
    }

    /// Regression (Option E backstop): `spectra_peaks` must never carry two `intensity array`
    /// columns. A mixed-precision mzML (profile MS1 with 64-bit intensity + centroid MS2) used to
    /// emit a second, all-null `intensity_f64*` column reusing `array_name: "intensity array"` — the
    /// peaks-schema sampler adds the source-precision (f64) intensity while the fixed-precision peak
    /// write path only fills the f32 primary. Readers resolving arrays by `array_name` (no
    /// `buffer_priority`) then clobbered the real f32 data with the null f64 → blank spectrum view.
    /// The writer now prunes the all-null duplicate from the finished facet. Both layouts are checked:
    /// point layout additionally regresses a Float64/Float32 write clash if the twin is dropped from
    /// the *write* schema, so this guards that E prunes at OUTPUT (post-write), not at schema time.
    #[test]
    fn peaks_facet_has_single_intensity_array_column() {
        use mzpeak_prototyping::chunk_series::ChunkingStrategy;
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        use std::fs;

        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/mixed_precision.mzML");
        assert!(input.exists(), "fixture missing: {}", input.display());

        fn count_intensity(fields: &arrow::datatypes::Fields) -> usize {
            fields
                .iter()
                .map(|f| match f.data_type() {
                    arrow::datatypes::DataType::Struct(children) => count_intensity(children),
                    _ => (f.metadata().get("array_name").map(String::as_str)
                        == Some("intensity array")) as usize,
                })
                .sum()
        }

        // Point layout exercises the full fix chain — #1 coalesce-by-accession (one intensity
        // column), #2 precision coercion (f64 raw intensity cast into the f32 primary, no clash), and
        // the #3 invariant debug_assert — via the array_map write path. It cannot see #1 regress on its
        // own: the post-write prune drops an all-null `point` twin, so a sampler that adds one again
        // still ends with one column. The chunked layout (the converter's default, numpress-linear at
        // 50 Th) is outside the prune's scope, so there #1 alone keeps the second 'intensity array'
        // out. Release profile only: in debug the chunked write trips a separate, pre-existing
        // chunk-facet spill `debug_assert` unrelated to the twin.
        let cases: [(&str, Option<ChunkingStrategy>); 2] = [
            ("point", None),
            ("chunked", Some(ChunkingStrategy::NumpressLinear { chunk_size: 50.0 })),
        ];
        for (tag, chunk) in cases {
            let scratch =
                std::env::temp_dir().join(format!("mzpc-peaks-{tag}-{}", std::process::id()));
            fs::create_dir_all(&scratch).unwrap();
            let output = scratch.join("mixed.mzpeak");
            let _ = fs::remove_file(&output);

            // synth_chroms=true mirrors the CLI default. (An unrelated pre-existing point-layout write
            // clash triggers only with --no-chromatograms + mixed precision; not this test's concern.)
            super::convert_file(&input, &output, chunk, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, None)
                .unwrap_or_else(|e| panic!("[{tag}] conversion failed: {e:#}"));

            let f = fs::File::open(&output).unwrap();
            let mut zip = zip::ZipArchive::new(f).unwrap();
            let peaks = extract_zip_entry(&mut zip, "spectra_peaks.parquet", &scratch);
            let schema = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&peaks).unwrap())
                .unwrap()
                .schema()
                .clone();
            let n = count_intensity(schema.fields());
            let _ = fs::remove_dir_all(&scratch);
            assert_eq!(
                n, 1,
                "[{tag}] spectra_peaks must have exactly one 'intensity array' column (no null twin); got {n} in {:?}",
                schema.fields().iter().map(|f| f.name()).collect::<Vec<_>>()
            );
        }
    }

    /// `--to mzml` lane: converting an mzML input to mzML must preserve the spectra (count + data)
    /// via the mzdata writer. Uses the committed mixed-precision fixture (3 profile MS1 + 3 centroid
    /// MS2) and re-reads the output to confirm a faithful round-trip.
    #[test]
    fn mzml_output_preserves_spectra() {
        use mzdata::prelude::SpectrumSource;
        use std::fs;

        let input = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/mixed_precision.mzML");
        assert!(input.exists(), "fixture missing: {}", input.display());
        let scratch = std::env::temp_dir().join(format!("mzpc-mzml-{}", std::process::id()));
        fs::create_dir_all(&scratch).unwrap();
        let out = scratch.join("out.mzML");

        super::convert_to_mzml(&input, &out, false, None).expect("mzML conversion");

        // Output is XML mzML (not a zip), and re-reads to the same spectra: the count, then each
        // spectrum's m/z and intensity arrays against the source's.
        let head = fs::read(&out).unwrap();
        let is_mzml = head.starts_with(b"<?xml") || head.windows(5).any(|w| w == b"<mzML");
        fn read_all(p: &std::path::Path) -> Vec<mzdata::spectrum::MultiLayerSpectrum> {
            super::MZReaderType::<_, super::CentroidPeak, super::DeconvolutedPeak>::open_path(p)
                .unwrap_or_else(|e| panic!("reopen {}: {e}", p.display()))
                .iter()
                .collect()
        }
        let (source, written) = (read_all(&input), read_all(&out));
        let _ = fs::remove_dir_all(&scratch);
        assert!(is_mzml, "output is not mzML XML");
        assert_eq!(written.len(), 6, "expected 6 spectra in the mzML output, got {}", written.len());
        for (s, w) in source.iter().zip(&written) {
            use mzdata::prelude::SpectrumLike;
            let (sa, wa) = (s.raw_arrays().expect("source arrays"), w.raw_arrays().expect("written arrays"));
            assert_eq!(wa.mzs().unwrap(), sa.mzs().unwrap(), "{}: m/z array", s.id());
            assert_eq!(wa.intensities().unwrap(), sa.intensities().unwrap(), "{}: intensity array", s.id());
        }
    }

    /// The timsTOF fixture of the corpus-gated tests below: the same run tests/tdf_*.rs pin as DOT_D.
    const TDF_2485: &str = "ims-examples/PXD059079/20230830_100SPD_NCI7_0p12ng_HS_01_S1-B1_1_2485.d";
    /// ProteoWizard's SCIEX SWATH centroid example, gzipped: every spectrum sits on the TOF lattice.
    const SWATH_GZ: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/swath.api-sample-centroid.mzML.gz");

    /// Removes a scratch directory when a test ends, pass or fail. The ims-compact pair wrote about
    /// 1.75 GB per archive into a new pid-named directory on every run and never removed it.
    struct RmDir(std::path::PathBuf);
    impl Drop for RmDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A CENTROID-ONLY archive must return its signal through `get_spectrum_by_id`, not just
    /// `get_spectrum_by_index`. `get_spectrum_by_id` used to call `get_spectrum_arrays`
    /// unconditionally, which reads only the `spectra_data` facet — so every peak living in
    /// `spectra_peaks` was invisible by ID and the call returned an empty spectrum. Centroid-only
    /// archives are the common case for several vendors, so this was a silent hole in the API.
    /// The committed centroid-only fixture exercises exactly this: every spectrum is centroid, so
    /// `spectra_data` stays empty and all the signal lives in `spectra_peaks`.
    #[test]
    fn by_id_reads_the_peaks_facet_on_a_centroid_only_archive() {
        use mzdata::io::DetailLevel;
        use mzdata::prelude::SpectrumSource;
        use mzpeak_prototyping::MzPeakReader;
        use std::fs;

        let input = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny_centroid_only.mzML"));
        // Unique per process: this test binary gets run more than once in a single `cargo test`
        // invocation, and a shared fixed path made the two runs delete each other's output mid-write.
        let tmp = std::env::temp_dir().join(format!("mzpc_by_id_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let out = tmp.join("out.mzpeak");
        super::convert_file(
            &input,
            &out,
            Some(super::ChunkingStrategy::NumpressLinear { chunk_size: 50.0 }),
            3,
            None,
            true,
            Some(super::TofGridMode::Off),
            &[],
            None,
            true,
            None,
        )
        .unwrap();

        let mut reader = MzPeakReader::new(&out).unwrap();
        reader.set_detail_level(DetailLevel::Full);
        let by_index = reader.get_spectrum_by_index(0).expect("spectrum 0 by index");
        let id = by_index.id().to_string();
        let n_index = by_index.peaks().len();
        assert!(n_index > 0, "fixture is not carrying signal; test is vacuous");

        let by_id = reader.get_spectrum_by_id(&id).expect("spectrum by id");
        assert_eq!(
            by_id.peaks().len(),
            n_index,
            "by-id returned {} points but by-index returned {n_index} for {id}",
            by_id.peaks().len()
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A chromatogram-only archive (0 spectra) must reach mzML with its quantitative traces intact —
    /// through the mzPeak→mzML export and again through the mzML→mzML lane, where the 0-spectra
    /// "Run to Run" writer crash lived. The source is written here by mzdata from the committed
    /// tiny.pwiz fixture's `sic` trace, so it is a valid indexedmzML — mzdata enumerates chromatograms
    /// only through that index — and the test runs everywhere. It used to pin a corpus archive whose
    /// contents had drifted away from this description, and it compared chromatogram COUNTS, which a
    /// duplicated summary or a blank trace also satisfies. Here the non-summary trace — tiny.pwiz's
    /// selected-ion current — must keep its id, its point counts and its intensities at each hop, and
    /// each mzML must carry exactly one TIC and one base-peak trace.
    #[test]
    fn mzml_output_preserves_srm_chromatograms() {
        use mzdata::prelude::{ChromatogramLike, ChromatogramSource, MSDataFileMetadata};

        type Reader = super::MZReaderType<std::fs::File, super::CentroidPeak, super::DeconvolutedPeak>;
        let is_tic = |c: &super::Chromatogram| matches!(c.chromatogram_type(), super::ChromatogramType::TotalIonCurrentChromatogram);
        let is_bpc = |c: &super::Chromatogram| matches!(c.chromatogram_type(), super::ChromatogramType::BasePeakChromatogram);
        // (id, time points, intensity points, intensity sum) of every non-summary trace, plus the number
        // of TIC and base-peak traces.
        type Trace = (String, usize, usize, f64);
        let profile = |chroms: Vec<super::Chromatogram>| -> (Vec<Trace>, usize, usize) {
            let traces = chroms.iter().filter(|c| !is_tic(c) && !is_bpc(c))
                .map(|c| {
                    let intensity = c.intensity().map(|v| v.to_vec()).unwrap_or_default();
                    let sum = intensity.iter().map(|&x| x as f64).sum::<f64>();
                    (c.id().to_string(), c.time().map(|t| t.len()).unwrap_or(0), intensity.len(), sum)
                })
                .collect();
            (traces, chroms.iter().filter(|c| is_tic(c)).count(), chroms.iter().filter(|c| is_bpc(c)).count())
        };
        let of_mzml = |p: &std::path::Path| profile(Reader::open_path(p).expect("reopen mzML").iter_chromatograms().collect());

        let dir = scratch("srm");
        let src = dir.join("chromatograms_only.mzML");
        {
            let mut tiny = Reader::open_path(TINY).expect("open tiny.pwiz");
            let traces: Vec<super::Chromatogram> = tiny.iter_chromatograms().filter(|c| !is_tic(c) && !is_bpc(c)).collect();
            let mut w = mzdata::io::mzml::MzMLWriter::new(fs::File::create(&src).unwrap());
            w.copy_metadata_from(&tiny);
            w.set_spectrum_count(0);
            w.start_spectrum_list().unwrap();
            for c in &traces {
                w.write_chromatogram(c).unwrap();
            }
            w.close().unwrap();
        }
        let want = of_mzml(&src).0;
        assert_eq!(want.iter().map(|t| (t.0.as_str(), t.1, t.2)).collect::<Vec<_>>(), [("sic", 10, 10)],
            "the source carries tiny.pwiz's selected-ion trace and no spectra");
        assert!(want[0].3 > 0.0, "the trace is not blank");
        // Ids and point counts exactly; intensities by their sum, within float32 round-off.
        let same = |got: &[Trace], lane: &str| {
            assert_eq!(got.len(), want.len(), "{lane}: {got:?} vs {want:?}");
            for (g, w) in got.iter().zip(&want) {
                assert_eq!((&g.0, g.1, g.2), (&w.0, w.1, w.2), "{lane} keeps the trace's id and point counts");
                assert!((g.3 - w.3).abs() <= 1e-6 * w.3.abs(), "{lane} keeps its intensities: sum {} vs {}", g.3, w.3);
            }
        };

        let archive = dir.join("chromatograms_only.mzpeak");
        let hop1 = dir.join("hop1.mzML");
        let hop2 = dir.join("hop2.mzML");
        for (from, to) in [(&src, &archive), (&archive, &hop1), (&hop1, &hop2)] {
            let args: Vec<&std::ffi::OsStr> = vec![from.as_os_str(), "-o".as_ref(), to.as_os_str(), "--force".as_ref()];
            let (ok, _, err) = run_bin(&args, &[]);
            assert!(ok, "{} → {} must not fail: {err}", from.display(), to.display());
        }
        let in_archive = {
            let mut r = mzpeak_prototyping::MzPeakReader::new(&archive).expect("open the archive");
            let n = r.count_chromatograms();
            profile((0..n).filter_map(|i| r.get_chromatogram_by_index(i)).collect())
        };
        let (after_export, after_relay) = (of_mzml(&hop1), of_mzml(&hop2));
        let _ = fs::remove_dir_all(&dir);
        same(&in_archive.0, "the archive");
        for (lane, (traces, tic, bpc)) in [("mzPeak → mzML", after_export), ("mzML → mzML", after_relay)] {
            same(&traces, lane);
            assert_eq!((tic, bpc), (1, 1), "{lane} writes one TIC and one base-peak trace, never a duplicate");
        }
    }

    /// Flatten a peaks/data schema to the leaf column names — the v0.7 layout nests the signal
    /// columns inside a top-level `point`/`chunk` struct, so a root-level lookup finds nothing.
    fn leaf_column_names(schema: &arrow::datatypes::Schema) -> Vec<String> {
        schema
            .fields()
            .iter()
            .flat_map(|f| match f.data_type() {
                arrow::datatypes::DataType::Struct(kids) => {
                    kids.iter().map(|k| k.name().clone()).collect::<Vec<_>>()
                }
                _ => vec![f.name().clone()],
            })
            .collect()
    }


    /// B.4 regression (frame-preserving ims-compact). Corpus-gated: needs a real timsTOF `.d`
    /// (2485.d, 142 MB), too large to vendor. Convert it and assert the peak facet carries
    /// `mean_inverse_reduced_ion_mobility` (MS:1003006) and that #spectra == #TDF frames
    /// (one spectrum per FRAME, not per mobility scan). `#[ignore]` by default; run with:
    ///   `cargo test --release ims_compact_is_frame_preserving -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the 142 MB 2485.d timsTOF corpus fixture (MZPEAK_CORPUS); run with --include-ignored"]
    fn ims_compact_is_frame_preserving() {
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        use std::fs;

        // Pinned, not searched: a sorted walk of the corpus took whichever TDF sorted first, which had
        // quietly become a 1.7 GB run rather than the SBA415 this doc used to name.
        let Some(input) = crate::corpus_gate::corpus_path(TDF_2485) else { return };
        let input = input.as_path();

        // A directory of its own. `contract_ims_compact_calibration_keys` converts the same `.d` and extracts the same facet
        // names; with the one `mzpc-test-{pid}` both used to share, a parallel run let one test
        // truncate the Parquet file the other had just opened ("Parquet file too small. Size is 0").
        let scratch = &scratch("ims-frame-preserving");
        let scratch = scratch.as_path();
        let _rm = RmDir(scratch.to_path_buf());
        let output = scratch.join("ims_compact.mzpeak");
        let _ = fs::remove_file(&output);

        super::convert_ims_compact_archive(input, &output, 3, None, false, true, false, 50.0).expect("ims-compact conversion");

        // Crack the zip archive and extract facets to scratch files (File: ChunkReader).
        let f = fs::File::open(&output).unwrap();
        let mut zip = zip::ZipArchive::new(f).unwrap();

        // (a) the peak facet is the grid layout — `mz_grid` + `mean_inverse_reduced_ion_mobility_grid`
        // (MS:1003006) — and the mobility grid is POPULATED, not merely declared: through the reader
        // every point carries its scan's 1/K0, inside the acquisition's mobility range, and the
        // values vary (a constant is a placeholder, not a mobility).
        let peaks_path = extract_zip_entry(&mut zip, "spectra_peaks.parquet", scratch);
        let builder =
            ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&peaks_path).unwrap()).unwrap();
        let cols = leaf_column_names(builder.schema());
        for col in ["mz_grid", "mean_inverse_reduced_ion_mobility_grid"] {
            assert!(cols.iter().any(|n| n.starts_with(col)), "spectra_peaks must carry `{col}`; got {cols:?}");
        }
        assert!(!cols.iter().any(|n| n == "tof"), "no point-layout `tof` column any more; got {cols:?}");
        let conn = rusqlite::Connection::open_with_flags(
            input.join("analysis.tdf"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let global = |k: &str| -> f64 {
            conn.query_row("SELECT Value FROM GlobalMetadata WHERE Key = ?1", [k], |r| r.get::<_, String>(0))
                .unwrap_or_else(|e| panic!("GlobalMetadata {k}: {e}"))
                .trim()
                .parse()
                .unwrap()
        };
        let (lo, hi) = (global("OneOverK0AcqRangeLower"), global("OneOverK0AcqRangeUpper"));
        let mut reader = mzpeak_prototyping::MzPeakReader::new(&output).unwrap();
        let (mut points, mut min, mut max) = (0usize, f64::INFINITY, f64::NEG_INFINITY);
        for i in (0..reader.len() as u64).step_by(97) {
            let Some(arrays) = reader.get_spectrum_peak_arrays_for(i).unwrap() else { continue };
            let (k0, _) = arrays.ion_mobility().expect("1/K0 on every frame with points");
            points += k0.len();
            for v in k0.iter() {
                min = min.min(*v);
                max = max.max(*v);
            }
        }
        assert!(points > 0, "the peak facet holds no points");
        // The vendor's ModelType-2 calibration puts the first and last scan a few 1e-4 Vs/cm²
        // outside the NOMINAL acquisition range (2485.d: 0.70050..1.45032 against 0.70..1.45);
        // timsrust's linear map, which this test read through 0.13, is pinned to the nominal
        // bounds by construction. A 1 % margin separates that from a wrong column.
        let margin = 0.01 * (hi - lo);
        assert!(
            lo - margin <= min && max <= hi + margin && min < max,
            "1/K0 spans {min}..{max}; the acquisition range is {lo}..{hi}, and a real mobility varies"
        );

        // (b) #spectra == #TDF frames (one spectrum per frame).
        let n_frames = {
            let conn = rusqlite::Connection::open_with_flags(
                input.join("analysis.tdf"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            conn.query_row("SELECT COUNT(*) FROM Frames", [], |r| r.get::<_, i64>(0))
                .unwrap() as u64
        };
        // One row per spectrum in spectra_metadata.parquet; compare its row count to the frame count.
        let meta_path = extract_zip_entry(&mut zip, "spectra_metadata.parquet", scratch);
        let meta_builder =
            ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&meta_path).unwrap()).unwrap();
        let n_spectra: i64 = meta_builder.metadata().file_metadata().num_rows();
        assert_eq!(
            n_spectra as u64, n_frames,
            "expected one spectrum per TDF frame: {n_spectra} spectra vs {n_frames} frames"
        );
    }

    /// Regression: the ims-chunked path only chunked the PEAK facet while leaving the (empty,
    /// centroid-only) DATA facet at the point default — a mixed layout family for the `spectrum`
    /// entity (HUPO-PSI/mzPeak-specification#21). On 0.9.2 the writer aborted on it ("layout family
    /// mismatch between spectrum facets"); since 0.9.3 it only warns and writes the mixed archive.
    /// Both `spectrum` facets must declare the same family under --ims-chunked either way.
    /// Corpus-gated like `ims_compact_is_frame_preserving`; run with:
    ///   `cargo test --release ims_chunked_spectrum_facets_share_one_family -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the 142 MB 2485.d timsTOF corpus fixture (MZPEAK_CORPUS); run with --include-ignored"]
    fn ims_chunked_spectrum_facets_share_one_family() {
        use parquet::file::reader::{FileReader, SerializedFileReader};

        let Some(input) = crate::corpus_gate::corpus_path(TDF_2485) else { return };
        let scratch = scratch("ims-chunked-family");
        let _rm = RmDir(scratch.clone());
        let output = scratch.join("ims_chunked.mzpeak");

        // ims_chunked = true: the configuration that wrote a point data facet beside chunked peaks.
        super::convert_ims_compact_archive(&input, &output, 3, None, false, true, true, 50.0).expect("--ims-chunked conversion");

        // The family is declared in each facet's footer as `spectrum_array_index.prefix`.
        let mut zip = zip::ZipArchive::new(fs::File::open(&output).unwrap()).unwrap();
        let family_of = |zip: &mut zip::ZipArchive<fs::File>, member: &str| -> (String, i64) {
            let path = extract_zip_entry(zip, member, &scratch);
            let reader = SerializedFileReader::new(fs::File::open(&path).unwrap()).unwrap();
            let meta = reader.metadata().file_metadata();
            let index = meta
                .key_value_metadata()
                .and_then(|kvs| kvs.iter().find(|kv| kv.key == "spectrum_array_index"))
                .and_then(|kv| kv.value.clone())
                .unwrap_or_else(|| panic!("{member} has no spectrum_array_index"));
            let index: serde_json::Value = serde_json::from_str(&index).unwrap();
            (index["prefix"].as_str().unwrap().to_string(), meta.num_rows())
        };
        let (data_family, _) = family_of(&mut zip, "spectra_data.parquet");
        let (peaks_family, peak_rows) = family_of(&mut zip, "spectra_peaks.parquet");
        assert!(peak_rows > 0, "spectra_peaks is empty; the fixture carries no signal");
        assert_eq!(peaks_family, "chunk", "--ims-chunked must write a chunked peak facet");
        assert_eq!(
            data_family, peaks_family,
            "spectra_data ('{data_family}') and spectra_peaks ('{peaks_family}') are both \
             `entity_type: spectrum` and MUST share one layout family"
        );
    }

    /// The same pin without the corpus. The family is fixed when the writers are built, so two
    /// synthetic frames through `write_ims_compact_archive_impl` show it: under `--ims-chunked` both
    /// `spectrum` facets must declare `chunk` (the empty data facet used to be `point`).
    #[test]
    fn ims_chunked_spectrum_facets_share_one_family_without_the_corpus() {
        use mzpeak_prototyping::grid::GridModelLike;
        use parquet::file::reader::{FileReader, SerializedFileReader};

        let dir = scratch("ims-chunked-synthetic");
        let output = dir.join("synthetic.mzpeak");
        // m/z = (10 + 2e-5·tof)² spans 144–256 Th over these bins, so 50-Th chunks split each frame.
        // The chord as an MS:1003825 model (a TDF without MzCalibration rows), plain 1/K0 values.
        let model = mzpeak_prototyping::grid::GridEncoding::from_parameters(
            mzpeak_prototyping::grid::SquareRootLinearGrid::ACCESSION, &[10.0, 2e-5, 1.0]).unwrap();
        let frame = |i: usize, int_intensity: bool| -> anyhow::Result<MultiLayerSpectrum> {
            let tof = [100_000i32, 150_000, 200_000, 300_000];
            let (counts, floats) = ([1i32, 2, 3, 4], [1.0f32, 2.0, 3.0, 4.0]);
            let (arrays, _) = crate::bruker_native::ims_grid_arrays(
                &tof,
                if int_intensity { crate::bruker_native::ImsIntensity::Counts(&counts) } else { crate::bruker_native::ImsIntensity::Float(&floats) },
                crate::bruker_native::ImsMobility::Values(&[1.0f64, 1.05, 1.1, 1.2]),
                &model,
            )?;
            let descr = SpectrumDescription {
                id: format!("frame={}", i + 1),
                index: i,
                ms_level: 1,
                signal_continuity: mzdata::spectrum::SignalContinuity::Centroid,
                ..Default::default()
            };
            Ok(MultiLayerSpectrum::new(descr, Some(arrays), None, None))
        };
        type Parallel = fn(usize, bool) -> anyhow::Result<MultiLayerSpectrum>;
        // The input is only named: without an analysis.tdf the vendor calibration block is skipped.
        super::write_ims_compact_archive_impl::<_, Parallel>(
            &dir.join("synthetic.d"), &output, 3, None, false, 10.0, 2e-5, "global_metadata", 2,
            50.0, false, crate::bruker_native::mz_model_summary(&Default::default()), None, super::Driver::Serial(frame),
        )
        .expect("--ims-chunked write");

        let mut zip = zip::ZipArchive::new(fs::File::open(&output).unwrap()).unwrap();
        let family_of = |zip: &mut zip::ZipArchive<fs::File>, member: &str| -> (String, i64) {
            let path = extract_zip_entry(zip, member, &dir);
            let reader = SerializedFileReader::new(fs::File::open(&path).unwrap()).unwrap();
            let meta = reader.metadata().file_metadata();
            let index = meta
                .key_value_metadata()
                .and_then(|kvs| kvs.iter().find(|kv| kv.key == "spectrum_array_index"))
                .and_then(|kv| kv.value.clone())
                .unwrap_or_else(|| panic!("{member} has no spectrum_array_index"));
            let index: serde_json::Value = serde_json::from_str(&index).unwrap();
            (index["prefix"].as_str().unwrap().to_string(), meta.num_rows())
        };
        let (data_family, _) = family_of(&mut zip, "spectra_data.parquet");
        let (peaks_family, peak_rows) = family_of(&mut zip, "spectra_peaks.parquet");
        assert!(peak_rows > 0, "the synthetic frames wrote no peaks");
        assert_eq!((data_family.as_str(), peaks_family.as_str()), ("chunk", "chunk"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--agilent-grid`'s writer: one gridded profile spectrum, shaped as `agilent_grid_spectrum`
    /// builds it (grid values + the `MS:1003825` model on the m/z array, a user param naming the
    /// calibration row), goes through the lane's own builder and comes back through the reader as
    /// an `MS:1003826` grid row holding the vendor's bin ordinals.
    #[test]
    fn agilent_grid_schema_writes_a_gridded_profile_spectrum() {
        use mzpeak_prototyping::MzPeakReader;

        let dir = scratch("agilent-grid-schema");
        let path = dir.join("grid.mzpeak");
        let level = parquet::basic::ZstdLevel::try_new(3).unwrap();
        let build = |k: &[i32], inten: &[f32]| {
            let (arrays, recon) = super::sqrt_grid_arrays(0.5, 1e-4, k, inten).unwrap();
            let mut descr = SpectrumDescription::default();
            descr.id = "scan=1".into();
            descr.ms_level = 1;
            descr.signal_continuity = mzdata::spectrum::SignalContinuity::Profile;
            descr.add_param(Param::new_key_value("agilent_calibration_id", 1i64));
            super::set_gridded_spectrum_summary(&mut descr, &recon, inten);
            let spec: MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak> = MultiLayerSpectrum::new(descr, Some(arrays), None, None);
            (spec, recon)
        };
        let (probe, _) = build(&[1000, 1001, 1002], &[3.0, 7.0, 2.0]);
        let mut writer = super::agilent_grid_writer_builder(level, probe).build(fs::File::create(&path).unwrap(), true);
        let (spec, want) = build(&[1000, 1001, 1002], &[3.0, 7.0, 2.0]);
        writer.write_spectrum(&spec).unwrap();
        super::finish_chromatograms(&mut writer, &dir, &super::Ms1Chroms::default(), std::iter::empty(), false).unwrap();
        writer.finish_parquet().unwrap().finish().unwrap();

        let mut zip = zip::ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let data = extract_zip_entry(&mut zip, "spectra_data.parquet", &dir);
        let batch = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&data).unwrap())
            .unwrap()
            .build()
            .unwrap()
            .next()
            .expect("spectra_data holds the spectrum")
            .unwrap();
        let chunk = batch.column_by_name("chunk").unwrap().as_any().downcast_ref::<arrow::array::StructArray>().unwrap();
        assert!(chunk.column_by_name("mz_grid").is_some(), "the data facet is a grid chunk facet");
        let mut reader = MzPeakReader::new(&path).unwrap();
        let got = reader.get_spectrum_arrays(0).unwrap().expect("arrays").mzs().unwrap().to_vec();
        assert_eq!(got, want, "the grid values read back exactly");
        let meta = reader.get_spectrum_metadata(0).unwrap().unwrap();
        assert!(
            meta.params().iter().any(|p| p.name == "agilent_calibration_id"),
            "the calibration row selector survives as a spectrum parameter: {:?}",
            meta.params()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A-contract lock-in. Asserts the calibration index keys + peak/grid column names don't get
    /// renamed out from under readers. Corpus-gated (`#[ignore]`) because it converts real `.d`
    /// inputs. Run with `cargo test --release contract_ -- --ignored`.
    #[test]
    #[ignore = "needs the 142 MB 2485.d timsTOF corpus fixture (MZPEAK_CORPUS); run with --include-ignored"]
    fn contract_ims_compact_calibration_keys() {
        use std::fs;
        use std::io::Read;

        // Pinned, not searched: a sorted walk of the corpus took whichever TDF sorted first, which had
        // quietly become a 1.7 GB run rather than the SBA415 this doc used to name.
        let Some(input) = crate::corpus_gate::corpus_path(TDF_2485) else { return };
        let input = input.as_path();
        // A directory of its own. `ims_compact_is_frame_preserving` converts the same `.d` and extracts the same facet
        // names; with the one `mzpc-test-{pid}` both used to share, a parallel run let one test
        // truncate the Parquet file the other had just opened ("Parquet file too small. Size is 0").
        let scratch = &scratch("ims-calibration-contract");
        let scratch = scratch.as_path();
        let _rm = RmDir(scratch.to_path_buf());
        let output = scratch.join("contract.mzpeak");
        let _ = fs::remove_file(&output);
        super::convert_ims_compact_archive(input, &output, 3, None, false, true, false, 50.0).expect("ims-compact conversion");

        let f = fs::File::open(&output).unwrap();
        let mut zip = zip::ZipArchive::new(f).unwrap();
        let mut idx_bytes = Vec::new();
        zip.by_name("mzpeak_index.json")
            .expect("mzpeak_index.json present")
            .read_to_end(&mut idx_bytes)
            .unwrap();
        let idx: serde_json::Value = serde_json::from_slice(&idx_bytes).unwrap();
        let cal = idx
            .get("metadata")
            .and_then(|m| m.get("ims_calibration"))
            .expect("metadata.ims_calibration present");
        for key in ["codec", "layout", "tof_encoding", "mz_grid", "ion_mobility_grid", "chord"] {
            assert!(cal.get(key).is_some(), "ims_calibration missing key `{key}`: {cal}");
        }
        assert_eq!(cal.get("codec").and_then(|v| v.as_str()), Some("ims-compact"));
        assert_eq!(cal["tof_encoding"], "grid");
        assert_eq!(cal["exact"], true);
        assert_eq!(cal["mz_grid"]["column"], "chunk.mz_grid");
        assert_eq!(cal["ion_mobility_grid"]["column"], "chunk.mean_inverse_reduced_ion_mobility_grid");
        let cal = &cal["chord"];
        // Present is not the contract; a reader decodes with the VALUES. `(a, b)` is timsrust's
        // two-point chord through GlobalMetadata — m/z = MzAcqRangeLower at tof 0 and MzAcqRangeUpper
        // at tof = DigitizerNumSamples — recomputed here from analysis.tdf, not taken from the converter.
        let conn = rusqlite::Connection::open_with_flags(
            input.join("analysis.tdf"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let global = |k: &str| -> f64 {
            conn.query_row("SELECT Value FROM GlobalMetadata WHERE Key = ?1", [k], |r| r.get::<_, String>(0))
                .unwrap_or_else(|e| panic!("GlobalMetadata {k}: {e}"))
                .trim()
                .parse()
                .unwrap()
        };
        let a = global("MzAcqRangeLower").sqrt();
        let b = (global("MzAcqRangeUpper").sqrt() - a) / global("DigitizerNumSamples");
        let (got_a, got_b) = (cal["a"].as_f64().expect("a is a number"), cal["b"].as_f64().expect("b is a number"));
        // `b` is recovered as sqrt((a+b)²) − sqrt(a²), a difference of two ~10s: ~1e-10 relative.
        assert!((got_a - a).abs() <= 1e-12 * a, "ims_calibration.a = {got_a}; the chord's sqrt(MzAcqRangeLower) = {a}");
        assert!((got_b - b).abs() <= 1e-8 * b, "ims_calibration.b = {got_b}; the chord's slope = {b}");
        assert_eq!(cal["mz_from_tof"], "(a + b*tof)^2");
        assert_eq!(cal["source"], "global_metadata", "the native lane's chord comes from GlobalMetadata");
        // The vendor's exact calibration rides beside the two-point chord.
        let vmc = idx
            .get("metadata")
            .and_then(|m| m.get("vendor_mz_calibration"))
            .expect("metadata.vendor_mz_calibration present");
        assert!(
            vmc["mz_calibration"].as_array().is_some_and(|r| !r.is_empty()),
            "vendor_mz_calibration.mz_calibration must hold the MzCalibration rows: {vmc}"
        );
        for key in ["DigitizerNumSamples", "MzAcqRangeLower", "MzAcqRangeUpper"] {
            assert!(vmc["global_metadata"].get(key).is_some(), "global_metadata missing `{key}`: {vmc}");
            assert_eq!(vmc["global_metadata"][key].as_f64(), Some(global(key)), "global_metadata.{key}: {vmc}");
        }
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM MzCalibration", [], |r| r.get(0)).unwrap();
        assert_eq!(
            vmc["mz_calibration"].as_array().map(Vec::len),
            Some(rows as usize),
            "one entry per MzCalibration row: {vmc}"
        );
        // … and the per-frame inputs are spectra_metadata columns.
        let meta_path = extract_zip_entry(&mut zip, "spectra_metadata.parquet", scratch);
        let builder = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(&meta_path).unwrap(),
        )
        .unwrap();
        let cols = leaf_column_names(builder.schema());
        for suffix in ["_tdf_t1", "_tdf_t2", "_tdf_mz_calibration_id"] {
            assert!(
                cols.iter().any(|n| n.ends_with(suffix)),
                "spectra_metadata must carry a `*{suffix}` column; got {cols:?}"
            );
        }

        // peaks schema is the grid layout: `mz_grid`, no point-layout `tof`.
        let peaks_path = extract_zip_entry(&mut zip, "spectra_peaks.parquet", scratch);
        let builder = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(&peaks_path).unwrap(),
        )
        .unwrap();
        let cols = leaf_column_names(builder.schema());
        assert!(cols.iter().any(|n| n.starts_with("mz_grid")), "ims-compact peaks schema must carry `mz_grid`; got {cols:?}");
        assert!(!cols.iter().any(|n| n == "tof"), "no point-layout `tof` column; got {cols:?}");
    }

    /// Extract a named entry from an open zip archive to a scratch file and return its path.
    /// Lets the corpus tests open parquet facets as `File` (which implements `ChunkReader`) without
    /// pulling in the `bytes` crate as a direct dependency.
    fn extract_zip_entry(
        zip: &mut zip::ZipArchive<std::fs::File>,
        name: &str,
        scratch: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::io::Read;
        let mut buf = Vec::new();
        zip.by_name(name)
            .unwrap_or_else(|_| panic!("{name} present in archive"))
            .read_to_end(&mut buf)
            .unwrap();
        let out = scratch.join(name.replace('/', "_"));
        std::fs::write(&out, &buf).unwrap();
        out
    }

    #[test]
    fn expands_only_empty_referenceable_param_groups() {
        // empty self-closing def -> explicit open/close
        let h = r#"<list><referenceableParamGroup id="G" /></list>"#;
        // the space before '>' is preserved (valid XML); only the empty close is rewritten
        assert_eq!(
            expand_empty_param_groups(h),
            r#"<list><referenceableParamGroup id="G" ></referenceableParamGroup></list>"#
        );
        // a Ref (different element) and a non-empty group must be left untouched
        let keep = r#"<referenceableParamGroup id="G"><cvParam/></referenceableParamGroup><referenceableParamGroupRef ref="G"/>"#;
        assert_eq!(expand_empty_param_groups(keep), keep);
        // no group at all -> unchanged
        assert_eq!(expand_empty_param_groups("<run/>"), "<run/>");
    }

    // ── 0.9.13 options-and-levers review items (ledger M10–M13, M29–M31) ─────────────────────

    use super::{env_flag, refuse_unsupported_flags, Cli, Lane, Settings};
    use clap::Parser as _;
    use std::fs;

    /// The release binary the tests drive. Inside the bin crate's own test module cargo does NOT
    /// set `CARGO_BIN_EXE_<name>` (that is for integration tests), so this used to guess
    /// `<manifest>/target/release/mzpeak-convert` — wrong under any `CARGO_TARGET_DIR` and missing
    /// the `.exe` suffix, which is exactly how seven of these tests failed to SPAWN on the Windows
    /// box while passing here. The test executable itself lives in `<target>/<profile>/deps/`, so
    /// the built binary is two directories up, with the platform's executable suffix.
    fn built_binary() -> std::path::PathBuf {
        let exe = std::env::current_exe().expect("current_exe");
        let profile_dir = exe
            .parent()
            .and_then(|deps| deps.parent())
            .expect("test binary lives in <target>/<profile>/deps/");
        let bin = profile_dir.join(format!("mzpeak-convert{}", std::env::consts::EXE_SUFFIX));
        assert!(
            bin.is_file(),
            "built binary not found at {} — run `cargo build --release` first (tests drive the release binary)",
            bin.display()
        );
        bin
    }

    const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tiny.pwiz.1.1.mzML");

    /// Per-test scratch dir: the tests in this module run in parallel inside one process.
    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mzpc-a1-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Run the built binary with `args` and `envs`, returning (exit ok, stdout, stderr).
    /// The MZP vocabulary is a fixed snapshot (conformance.md): `cv/mzpeak.obo` states the version the
    /// `cv_list` entry names, the URI names the tag `mzp-cv-<version>`, and the file is the content
    /// that version was cut with — editing it without a bump fails here (it went from 5 to 10 terms
    /// as "0.1.0", review 2026-09-30).
    #[test]
    fn the_mzp_vocabulary_is_a_fixed_snapshot() {
        use sha2::{Digest, Sha256};
        let obo = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/cv/mzpeak.obo")).unwrap().replace("\r\n", "\n");
        let v = mzpeak_prototyping::param::MZP_CV_VERSION;
        assert!(obo.lines().any(|l| l == format!("data-version: {v}")), "cv/mzpeak.obo does not state data-version {v}");
        assert!(mzpeak_prototyping::param::MZP_CV_URI.contains(&format!("/mzp-cv-{v}/")), "{}", mzpeak_prototyping::param::MZP_CV_URI);
        let digest: String = Sha256::digest(obo.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            digest, "8becada8856f82ed35e0d8c439c5032eea9e5d635c021fb16dc9b4a1a81a96c5",
            "cv/mzpeak.obo changed: bump its data-version and MZP_CV_VERSION, move MZP_CV_URI to the new \
             tag, update this digest, and tag the release commit mzp-cv-<version>"
        );
    }

    /// `cv_list` declares the PSI-MS release its CURIEs resolve against: the `data-version` of the
    /// vocabulary mzdata embeds, raised to `MIN_PSI_MS_RELEASE` (4.2.18) while that is older, behind
    /// the tag of that release (archives declared 4.1.249 over mzdata's 4.1.258 through 0.16.0, and
    /// 4.1.258 through 0.18.0 while writing the grid placeholders MS:9999001/2). UO and IMS have no copy in mzdata to read — its units are a fixed list
    /// of accessions — so each stays pinned by hand, and the version it declares must name the release
    /// its URI pins.
    #[test]
    fn cv_list_declares_the_vocabulary_versions_the_archive_resolves_against() {
        let out = scratch("cv-versions").join("t.mzpeak");
        let (ok, _, err) = run_bin(&[TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let cvs = index_metadata(&out)["cv_list"].clone();
        let entry = |id: &str| cvs.as_array().unwrap().iter().find(|c| c["id"] == id).cloned().unwrap_or_else(|| panic!("no {id} in {cvs:#}"));
        let embedded = mzdata::params::MSVocabulary::init_static().version().version.clone().expect("the embedded PSI-MS states a data-version");
        // Never older than the release the Bruker grid terms MS:1004030/31 are in (4.2.10+).
        let declared = mzpeak_prototyping::param::newer_release(&embedded, mzpeak_prototyping::param::MIN_PSI_MS_RELEASE);
        assert_eq!(mzpeak_prototyping::param::newer_release(declared, "4.2.10"), declared);
        let ms = entry("MS");
        assert_eq!(ms["version"], declared, "{ms:#}");
        assert_eq!(ms["uri"], format!("https://raw.githubusercontent.com/HUPO-PSI/psi-ms-CV/v{declared}/psi-ms.obo"), "{ms:#}");
        let uo = entry("UO");
        let v = uo["version"].as_str().unwrap();
        assert!(uo["uri"].as_str().unwrap().contains(&format!("/releases/{v}/")), "{uo:#}");
        let ims: mzpeak_prototyping::param::ControlledVocabularyEntry = mzdata::params::ControlledVocabulary::IMS.into();
        let commit = ims.uri.split('/').nth(5).unwrap_or_default();
        assert!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "IMS is pinned to a commit: {}", ims.uri);
        assert_eq!(ims.version.as_deref(), Some("1.1.0"), "imagingMS.obo at that commit states data-version 1.1.0");
    }

    /// The `transformations` block reaches `data_processing_method_list`: this conversion's method
    /// carries each entry as a `transformation` userParam, and MS:1003901 first when an entry is a
    /// zero-intensity trim — in the index and in the metadata footers alike. Every term it holds is in
    /// the embedded vocabulary and every method keeps a child of MS:1000452 (the spec's
    /// `processingmethod_must`). An archive with no transformation keeps the method as it was.
    #[test]
    fn transformations_are_mirrored_into_the_conversion_s_processing_method() {
        use super::{convert_vendor_reader_tallied, VendorHints};
        use mzdata::params::MSVocabulary;

        let dir = scratch("mirror");
        let method = |archive: &std::path::Path| -> serde_json::Value {
            let meta = index_metadata(archive);
            let dp = meta["data_processing_method_list"].as_array().unwrap().iter().find(|dp| dp["id"] == "mzpeak_convert_conversion").cloned().unwrap();
            // The spectra_metadata footer carries the same list.
            let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
            let footer = parquet::file::reader::SerializedFileReader::new(bytes::Bytes::from({
                let mut v = Vec::new();
                zip.by_name("spectra_metadata.parquet").unwrap().read_to_end(&mut v).unwrap();
                v
            }))
            .unwrap();
            use parquet::file::reader::FileReader;
            let kv = footer.metadata().file_metadata().key_value_metadata().unwrap().iter().find(|kv| kv.key == "data_processing_method_list").unwrap().value.clone().unwrap();
            let listed: serde_json::Value = serde_json::from_str(&kv).unwrap();
            assert_eq!(listed, meta["data_processing_method_list"], "footer and index disagree");
            for m in meta["data_processing_method_list"].as_array().unwrap().iter().flat_map(|dp| dp["methods"].as_array().unwrap()) {
                let terms: Vec<mzdata::params::CURIE> =
                    m["parameters"].as_array().unwrap().iter().filter_map(|p| p["accession"].as_str()).map(|a| a.parse().unwrap()).collect();
                assert!(terms.iter().all(|t| MSVocabulary::get(*t).is_some()), "{terms:?}");
                assert!(terms.iter().any(|t| MSVocabulary::is_child_of(*t, mzdata::curie!(MS:1000452))), "{m:#}");
            }
            dp["methods"][0].clone()
        };
        let user_params = |m: &serde_json::Value| -> Vec<String> {
            m["parameters"].as_array().unwrap().iter().filter(|p| p["name"] == "transformation").map(|p| p["value"].as_str().unwrap().to_string()).collect()
        };
        let convert = |name: &str, mzs: &'static [f64], intens: &'static [f32]| {
            let out = dir.join(format!("{name}.mzpeak"));
            convert_vendor_reader_tallied(std::path::Path::new(TINY), &out, None, 1, None, false, VendorHints::default(), 4, |i| {
                Ok(spec_from(mzs, intens, i))
            })
            .unwrap();
            out
        };
        let masked = method(&convert("zero-run", &[100.0, 100.5, 101.0, 101.5, 102.0, 102.5], &[5.0, 0.0, 0.0, 0.0, 0.0, 9.0]));
        assert_eq!(masked["parameters"][0]["accession"], "MS:1003901", "{masked:#}");
        assert_eq!(masked["parameters"][0]["name"], "zero intensity point trimming");
        // …and the step is still a file format conversion: the term is this method's own, last,
        // and not the vendored writer's fallback for a method that states no data transformation
        // (with MS:1003901 stated the fallback left it out).
        let accessions: Vec<&str> = masked["parameters"].as_array().unwrap().iter().filter_map(|p| p["accession"].as_str()).collect();
        assert_eq!(accessions, ["MS:1003901", "MS:1000530"], "{masked:#}");
        assert_eq!(masked["parameters"].as_array().unwrap().last().unwrap()["accession"], "MS:1000530");
        assert_eq!(user_params(&masked), ["zero-run-mask"]);
        let unsorted = method(&convert("unsorted", &[101.0, 100.0, 102.0, 103.0], &[5.0, 6.0, 7.0, 9.0]));
        assert_eq!(user_params(&unsorted), ["sort-by-mz"]);
        assert!(!unsorted.to_string().contains("MS:1003901"), "{unsorted:#}");
        let verbatim = method(&convert("verbatim", &[100.0, 100.5, 101.0, 101.5], &[5.0, 0.0, 7.0, 9.0]));
        let names: Vec<&str> = verbatim["parameters"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["conversion options", "file format conversion"], "{verbatim:#}");

        // The mzML lane, whose block holds three entries: the same three, in its order.
        let out = dir.join("tiny.mzpeak");
        let (ok, _, err) = run_bin(&[TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let applied: Vec<String> = index_metadata(&out)["transformations"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
        assert_eq!(user_params(&method(&out)), applied);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two conversions of inputs with one stem in one process get a private copy each: the gunzip,
    /// UTF-8 and sanitized copies were named `<prefix>-<pid>-<stem>`, so the second wrote into the
    /// first's, and whichever finished first removed both ("writing transcoded …: Invalid argument").
    #[test]
    fn same_named_inputs_get_their_own_temp_copies() {
        let dir = scratch("temp-names");
        let latin1 = fs::read(TINY).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("run.mzML"), &latin1).unwrap();
            let mut gz = flate2::write::GzEncoder::new(fs::File::create(d.join("run.mzML.gz")).unwrap(), flate2::Compression::fast());
            gz.write_all(&latin1).unwrap();
            gz.finish().unwrap();
        }
        let first = super::transcode_to_utf8(&a.join("run.mzML")).unwrap().expect("the fixture is ISO-8859-1");
        let second = super::transcode_to_utf8(&b.join("run.mzML")).unwrap().unwrap();
        assert_ne!(first.dir, second.dir);
        drop(first);
        assert!(second.file.is_file(), "the first conversion's cleanup removed the second's copy");
        let first = super::gunzip_to_temp(&a.join("run.mzML.gz")).unwrap().unwrap();
        let second = super::gunzip_to_temp(&b.join("run.mzML.gz")).unwrap().unwrap();
        assert_ne!(first.dir, second.dir);
        drop(first);
        assert!(second.file.is_file());
        // An empty self-closing param group sends the header through the sanitized copy.
        let marker = "<referenceableParamGroupList count=\"2\">";
        let src = String::from_utf8_lossy(&latin1).replacen(marker, "<referenceableParamGroupList count=\"3\">\n<referenceableParamGroup id=\"empty\"/>", 1);
        for d in [&a, &b] {
            fs::write(d.join("run.mzML"), src.as_bytes()).unwrap();
        }
        let first = super::sanitize_param_groups(&a.join("run.mzML")).unwrap().expect("a sanitized copy");
        let second = super::sanitize_param_groups(&b.join("run.mzML")).unwrap().unwrap();
        assert_ne!(first, second);
        for p in [first, second] {
            fs::remove_file(p).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A conversion logs no vocabulary-cache ERROR lines (`MSVocabulary::init_static` in `main`).
    #[test]
    fn a_conversion_logs_no_vocabulary_cache_error() {
        let out = scratch("cv-static").join("t.mzpeak");
        let (ok, _, err) = run_bin(&[TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        assert!(!err.contains("vocabulary database"), "{err}");
    }

    fn run_bin(args: &[&std::ffi::OsStr], envs: &[(&str, &str)]) -> (bool, String, String) {
        let mut cmd = std::process::Command::new(built_binary());
        cmd.args(args);
        // A clean slate for every lever this module exercises, so an inherited shell variable
        // cannot decide a test.
        for v in ["RUST_LOG", "MZPC_DUMP_IM_TABLE", "MZPC_MAX_SPECTRA", "MZPC_SHIMADZU_PROBE"] {
            cmd.env_remove(v);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("running mzpeak-convert");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn index_metadata(archive: &std::path::Path) -> serde_json::Value {
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let mut bytes = Vec::new();
        zip.by_name("mzpeak_index.json").unwrap().read_to_end(&mut bytes).unwrap();
        let idx: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        idx["metadata"].clone()
    }

    fn zip_members(archive: &std::path::Path) -> Vec<String> {
        let zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        zip.file_names().map(str::to_string).collect()
    }

    /// M33 on the archive column: `spectra_metadata.spectrum_type` is the MS-level child term
    /// (MS:1000579 / MS:1000580) on every row, never the generic parent MS:1000294 that the lanes
    /// used to add blanket-fashion (which shadowed the writer's inference).
    #[test]
    fn spectrum_type_is_the_ms_level_child_never_the_generic_parent() {
        let dir = scratch("spectrum-type");
        let out = dir.join("tiny.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let mut zip = zip::ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
        let meta = extract_zip_entry(&mut zip, "spectra_metadata.parquet", &dir);
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            fs::File::open(&meta).unwrap(),
        )
        .unwrap()
        .build()
        .unwrap();
        let (mut types, mut levels): (Vec<String>, Vec<i64>) = (Vec::new(), Vec::new());
        for batch in reader {
            let batch = batch.unwrap();
            let col = batch.column_by_name("spectrum_type").expect("spectrum_type column");
            let col = col
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("spectrum_type is a string column");
            types.extend(col.iter().map(|v| v.unwrap_or("").to_string()));
            let level = batch.column_by_name("ms_level").expect("ms_level column");
            let level = arrow::compute::cast(level, &arrow::datatypes::DataType::Int64).unwrap();
            let level = level.as_any().downcast_ref::<arrow::array::Int64Array>().unwrap();
            levels.extend(level.iter().map(|v| v.expect("ms_level is set on every row")));
        }
        assert_eq!(types.len(), 4, "the fixture has four spectra");
        assert!(
            types.iter().all(|t| t == "MS:1000579" || t == "MS:1000580"),
            "every row must carry the MS1/MSn child term: {types:?}"
        );
        // …and the RIGHT child for the row's level. The fixture holds both levels, so a swapped or a
        // constant term cannot pass.
        assert_eq!(levels, [1, 2, 1, 1], "the fixture's MS levels");
        for (level, t) in levels.iter().zip(&types) {
            let want = if *level == 1 { "MS:1000579" } else { "MS:1000580" };
            assert_eq!(t, want, "ms_level {level} must carry {want}; rows {types:?} at levels {levels:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The `transformations` index block (invariant: every transformation declared) lists what was
    /// applied, not what was configured. On the fixture the generic lane masks nothing: its one
    /// profile spectrum (scan=20, 10 points) holds no run of zeros, so the mask the writer was built
    /// with never shortened a spectrum. Its MS1 spectra arrive out of time order (scan=19 at 5.89
    /// min, scan=21 with no start time, cycle 22 at 42.05 s), so the synthesized TIC and base-peak
    /// traces reach the writer unsorted and its backstop re-sorts them by time. The m/z encoding is
    /// the sample's choice: numpress-linear where the rule is skipped (`MZPC_ENCODING_PRESCAN=0`),
    /// delta otherwise — the fixture's 64-bit arrays hold integer m/z (0 to 20 in steps of 1 or 2),
    /// 32-bit values, which delta returns exactly although its chunks span more than a factor of
    /// two, so nothing is declared for it (through rc.2 `delta-ulp` was, from the declared type).
    #[test]
    fn transformations_block_declares_what_the_lane_applied() {
        let dir = scratch("transformations");
        let out = dir.join("tiny.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[("MZPC_ENCODING_PRESCAN", "0")]);
        assert!(ok, "{err}");
        let meta = index_metadata(&out);
        let applied: Vec<&str> = meta["transformations"]
            .as_array()
            .expect("metadata.transformations is a list")
            .iter()
            .map(|v| v.as_str().expect("entries are strings"))
            .collect();
        // The whole list — `contains` let through an entry nothing applied, or one listed twice. No
        // `sort-by-mz`: the fixture is already in m/z order. No `zero-run-mask`: no zero run. Its
        // `sic` is in seconds, stored in minutes.
        assert_eq!(applied, ["numpress-linear", "sort-by-time", "chromatogram-time-to-minutes"], "{applied:?}");
        assert!(meta.get("encoding_prescan").is_none(), "the skipped rule leaves no block: {meta:#}");
        // The default (the rule) and `--no-numpress` alike store the fixture's m/z as delta chunks:
        // the codec entry goes — the list follows the choice, not the lane — and delta declares
        // nothing, since every value is a 32-bit one (`mz_values_32bit`), though the chunks span
        // more than a factor of two. The rule says why; the explicit flag writes no block.
        for (tag, flag, env) in [("default", None, &[][..]), ("flag", Some("--no-numpress"), &[("MZPC_ENCODING_PRESCAN", "1")][..])] {
            let out2 = dir.join(format!("tiny-delta-{tag}.mzpeak"));
            let mut args: Vec<&std::ffi::OsStr> = vec![TINY.as_ref(), "-o".as_ref(), out2.as_os_str(), "--force".as_ref()];
            args.extend(flag.map(std::ffi::OsStr::new));
            let (ok, _, err) = run_bin(&args, env);
            assert!(ok, "{tag}: {err}");
            let meta = index_metadata(&out2);
            let applied: Vec<&str> =
                meta["transformations"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
            assert_eq!(applied, ["sort-by-time", "chromatogram-time-to-minutes"], "{tag}: {applied:?}");
            assert_eq!(meta["fidelity"]["mz_error"], serde_json::json!([]), "{tag}: {}", meta["fidelity"]);
            for facet in ["spectra_data", "spectra_peaks"] {
                assert_eq!((&meta["fidelity"][facet]["source_types"]["mz"], &meta["fidelity"][facet]["mz_values_32bit"]), (&serde_json::json!(["float64"]), &serde_json::json!(true)), "{tag} {facet}: {}", meta["fidelity"]);
            }
            let block = meta.get("encoding_prescan");
            if flag.is_none() {
                let block = block.expect("the rule states its choice");
                assert_eq!((&block["chosen"]["mz"], &block["basis"]), (&serde_json::json!("delta"), &serde_json::json!(super::encoding_prescan::Basis::ThirtyTwoBit.label())), "{block:#}");
                assert!(block.get("measured_bytes").is_none(), "no trial was needed: {block:#}");
            } else {
                assert!(block.is_none(), "{tag}: an explicit choice is not a measured one: {meta:#}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The writer-level entries follow the writer's counters on the vendor-reader seam: a profile
    /// with no zero run declares nothing, one with a run declares `zero-run-mask`, and a spectrum
    /// handed over out of m/z order declares `sort-by-mz` — the writer's re-sort backstop, which
    /// every native lane relies on and which no archive recorded before.
    #[test]
    fn writer_counters_decide_the_writer_level_transformations() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("writer-counters");
        let declared = |name: &str, mzs: &'static [f64], intens: &'static [f32]| -> Vec<String> {
            let out = dir.join(format!("{name}.mzpeak"));
            convert_vendor_reader_tallied(
                std::path::Path::new(TINY),
                &out,
                None,
                1,
                None,
                false,
                VendorHints::default(),
                4,
                |i| Ok(spec_from(mzs, intens, i)),
            )
            .unwrap();
            index_metadata(&out)["transformations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(declared("verbatim", &[100.0, 100.5, 101.0, 101.5], &[5.0, 0.0, 7.0, 9.0]), none);
        assert_eq!(
            declared("zero-run", &[100.0, 100.5, 101.0, 101.5, 102.0, 102.5], &[5.0, 0.0, 0.0, 0.0, 0.0, 9.0]),
            ["zero-run-mask"]
        );
        assert_eq!(declared("unsorted", &[101.0, 100.0, 102.0, 103.0], &[5.0, 6.0, 7.0, 9.0]), ["sort-by-mz"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The writer's two other re-sort backstops count as well: a chromatogram handed over out of time
    /// order declares `sort-by-time`, a wavelength spectrum out of wavelength order
    /// `sort-by-wavelength`, and the same data in order declares neither. Both backstops reordered
    /// stored data without a declaration before.
    #[test]
    fn writer_backstops_declare_chromatogram_and_wavelength_re_sorts() {
        use mzdata::io::MZReaderType;
        use mzpeak_prototyping::writer::AbstractMzPeakWriter;

        const PDA_UV: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pda_uv.pwiz.mzML");
        let dir = scratch("backstops");
        let ms = spec_from(&[100.0, 200.0, 300.0], &[1.0, 2.0, 3.0], 0);
        // A PDA wavelength spectrum of the fixture as pwiz wrote it, and the same one reversed.
        let mut reader = MZReaderType::<_, CentroidPeak, DeconvolutedPeak>::open_path(PDA_UV).unwrap();
        let uv = reader
            .iter()
            .find(|s| s.spectrum_type().is_some_and(|t| !t.is_mass_spectrum()))
            .expect("a wavelength spectrum in pda_uv.pwiz.mzML");
        let reversed_uv = {
            let mut arrays = BinaryArrayMap::new();
            for (t, a) in uv.raw_arrays().expect("wavelength arrays").iter() {
                let mut r = DataArray::wrap(t, a.dtype(), Vec::new());
                match a.dtype() {
                    BinaryDataArrayType::Float64 => r.update_buffer(&a.to_f64().unwrap().iter().rev().copied().collect::<Vec<_>>()),
                    BinaryDataArrayType::Float32 => r.update_buffer(&a.to_f32().unwrap().iter().rev().copied().collect::<Vec<_>>()),
                    other => panic!("unexpected {other:?} array in the fixture"),
                }
                .unwrap();
                r.unit = a.unit;
                arrays.add(r);
            }
            MultiLayerSpectrum::new(uv.description().clone(), Some(arrays), None, None)
        };
        let applied = |name: &str, uv: &MultiLayerSpectrum, times: &[f64]| -> Vec<String> {
            let path = dir.join(format!("{name}.mzpeak"));
            let mut writer = super::MzPeakWriterType::<fs::File>::builder()
                .sample_array_types_from_spectra(std::iter::once(ms.clone()))
                .build(fs::File::create(&path).unwrap(), true);
            writer.write_spectrum(&ms).unwrap();
            writer.write_spectrum(uv).unwrap();
            let tic = super::synth_chromatogram(
                "TIC",
                Param::builder().name("total ion current chromatogram").curie(mzdata::curie!(MS:1000235)).build(),
                times,
                &[6.0, 7.0, 8.0],
            )
            .unwrap();
            writer.write_chromatogram(&tic).unwrap();
            let applied = super::base_transformations(&writer);
            writer.finish_parquet().unwrap().finish().unwrap();
            applied
        };
        let none: Vec<String> = Vec::new();
        assert_eq!(applied("in-order", &uv, &[0.0, 1.0, 2.0]), none);
        assert_eq!(applied("time", &uv, &[0.0, 2.0, 1.0]), ["sort-by-time"]);
        assert_eq!(applied("wavelength", &reversed_uv, &[0.0, 1.0, 2.0]), ["sort-by-wavelength"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// M35: which timsTOF route built an archive. The fallback arm runs only on a native error that
    /// mentions `decompress`, and hands that error to the `conversion_route` block; any other error
    /// keeps the native lane's context, and success needs no fallback. Forced with injected errors:
    /// no committed TDF makes timsrust fail that way.
    #[test]
    fn ims_compact_fallback_arm_records_the_route_it_took() {
        use super::ims_compact_with_fallback;
        let input = std::path::Path::new("run.d");
        let mut taken = None;
        ims_compact_with_fallback(input, || Err(anyhow::anyhow!("frame 7: failed to decompress blob")), |route| {
            taken = Some(route);
            Ok(())
        })
        .unwrap();
        let (key, block) = taken.expect("a decompress error takes the fallback");
        assert_eq!(key, "conversion_route");
        assert_eq!(block["route"], "mzdata-fallback");
        assert_eq!(block["reader"], "mzdata");
        assert!(block["reason"].as_str().unwrap().contains("decompress"), "{block}");
        let mut called = false;
        let err = ims_compact_with_fallback(input, || Err(anyhow::anyhow!("no frames")), |_| {
            called = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!called, "only a decompress error falls back");
        assert!(format!("{err:#}").contains("ims-compact converting run.d"), "{err:#}");
        ims_compact_with_fallback(input, || Ok(()), |_| {
            called = true;
            Ok(())
        })
        .unwrap();
        assert!(!called, "success needs no fallback");
    }

    /// The route block the fallback hands over reaches the archive index through `convert_file`, and
    /// the plain mzdata lane states none.
    #[test]
    fn convert_file_writes_the_route_it_is_handed() {
        let dir = scratch("route");
        let out = dir.join("fallback.mzpeak");
        let route = super::conversion_route_block("mzdata-fallback", "mzdata", Some("frame 7: failed to decompress blob"));
        super::convert_file(std::path::Path::new(TINY), &out, None, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, Some(route))
            .unwrap();
        let meta = index_metadata(&out);
        assert_eq!(meta["conversion_route"]["route"], "mzdata-fallback", "{meta:#}");
        assert!(meta["conversion_route"]["reason"].as_str().unwrap().contains("decompress"));
        let plain = dir.join("plain.mzpeak");
        super::convert_file(std::path::Path::new(TINY), &plain, None, 3, None, true, Some(super::TofGridMode::Off), &[], None, true, None)
            .unwrap();
        assert!(index_metadata(&plain).get("conversion_route").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// One embed rule: a vendor directory's side-files go into `vendor/` under the policy on every
    /// lane (a Waters `.raw` or BAF `.d` embedded nothing through 0.11.5, and `--aux` did nothing on
    /// them), and `--aux` on a single-file input is named inert instead of passing silently.
    #[test]
    fn every_vendor_directory_embeds_its_side_files_and_aux_on_a_file_is_inert() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("embed-rule");
        let raw = dir.join("run.raw");
        fs::create_dir_all(&raw).unwrap();
        fs::write(raw.join("_HEADER.TXT"), "$$ Acquired Name: run\r\n").unwrap();
        fs::write(raw.join("_extern.inf"), "Created by 4.1\r\n").unwrap();
        let policy = crate::vendor::VendorPolicy::load(None, &["_extern.inf=drop".to_string()]).unwrap();
        let out = dir.join("run.mzpeak");
        convert_vendor_reader_tallied(&raw, &out, None, 1, Some(&policy), false, VendorHints::default(), 2, |i| {
            Ok(spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i))
        })
        .unwrap();
        let manifest = index_metadata(&out)["vendor_files"].clone();
        let actions: Vec<(String, String)> = manifest
            .as_array()
            .expect("a vendor_files manifest")
            .iter()
            .map(|e| (e["path"].as_str().unwrap().to_string(), e["action"].as_str().unwrap().to_string()))
            .collect();
        assert!(actions.contains(&("vendor/_HEADER.TXT.gz".to_string(), "embed".to_string())), "{actions:?}");
        assert!(actions.contains(&("_extern.inf".to_string(), "drop".to_string())), "the --aux rule applies: {actions:?}");
        assert!(zip_members(&out).iter().any(|m| m == "vendor/_HEADER.TXT.gz"));

        let tiny_out = dir.join("tiny.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), tiny_out.as_os_str(), "--force".as_ref(), "--aux".as_ref(), "*=drop".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        assert!(err.contains("--aux is inert"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A default archive of a BAF `.d`, an Agilent MassHunter `.d` or a Waters `.raw` does not embed
    /// the vendor's raw signal files, which are most of the directory's size (FM_1-1: `analysis.baf`
    /// is 714 MB beside a 109 MB archive; Capan2: 1.1 GB of `_FUNC*.DAT` and `_func*.cdt`). Each drop
    /// is recorded in `vendor_files`, everything that describes the run is still embedded, and an
    /// `--aux` rule spelt as a path inside the directory keeps a file.
    #[test]
    fn a_vendor_directorys_signal_files_stay_out_of_a_default_archive() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("signal-files");
        let layouts: [(&str, &[&str], &[&str]); 3] = [
            (
                "run.raw",
                &["_FUNC001.DAT", "_FUNC001.IDX", "_func001.cdt", "_func001.ind"],
                &["_HEADER.TXT", "_FUNC001.STS", "_CHRO001.DAT", "_CHROMS.INF"],
            ),
            (
                "baf.d",
                &["analysis.baf", "analysis.baf_idx", "analysis.baf_xtr", "BackgroundProfNeg.ami"],
                &["SampleInfo.xml", "results_1.mcf"],
            ),
            ("agilent.d", &["AcqData/MSProfile.bin"], &["AcqData/MSScan.bin", "AcqData/MSMassCal.bin", "AcqData/MSPeak.bin"]),
        ];
        let policy = crate::vendor::VendorPolicy::load(None, &["AcqData/MSPeak.bin=embed".to_string()]).unwrap();
        for (name, dropped, kept) in layouts {
            let input = dir.join(name);
            for member in dropped.iter().chain(kept) {
                let path = input.join(member);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, member.as_bytes()).unwrap();
            }
            let out = dir.join(format!("{name}.mzpeak"));
            convert_vendor_reader_tallied(&input, &out, None, 1, Some(&policy), false, VendorHints::default(), 2, |i| {
                Ok(spec_from(&[100.0 + i as f64, 200.0], &[1.0, 2.0], i))
            })
            .unwrap();
            let manifest = index_metadata(&out)["vendor_files"].clone();
            let action = |member: &str| -> String {
                let entry = manifest
                    .as_array()
                    .expect("a vendor_files manifest")
                    .iter()
                    .find(|e| [member.to_string(), format!("vendor/{member}"), format!("vendor/{member}.gz")].contains(&e["path"].as_str().unwrap().to_string()))
                    .unwrap_or_else(|| panic!("{name}: {member} is not in vendor_files: {manifest:#}"));
                entry["action"].as_str().unwrap().to_string()
            };
            let members = zip_members(&out);
            for member in dropped.iter().copied() {
                assert_eq!(action(member), "drop", "{name}: {member}");
                assert!(!members.iter().any(|m| m.starts_with(&format!("vendor/{member}"))), "{name}: {member} embedded");
            }
            for member in kept.iter().copied() {
                assert_eq!(action(member), "embed", "{name}: {member}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// `shimadzu:span-trim` is declared from the routes of the WRITTEN spectra: a run whose gridded
    /// spectra had no zero pad, or whose only padded spectra were schema probes, trimmed nothing
    /// stored. It used to be declared whenever the run-wide grid step was found.
    #[test]
    fn span_trim_is_declared_from_the_written_routes() {
        use super::{convert_vendor_reader_tallied, FacetRoutes, VendorHints, VendorSpectrum};

        let dir = scratch("span-trim");
        const LEN: usize = 20;
        let declared = |name: &str, trimmed: &dyn Fn(usize, usize) -> bool| -> Vec<String> {
            let calls = std::cell::Cell::new(0usize);
            let out = dir.join(format!("{name}.mzpeak"));
            convert_vendor_reader_tallied(std::path::Path::new(TINY), &out, None, 1, None, false, VendorHints::default(), LEN, |i| {
                calls.set(calls.get() + 1);
                Ok(VendorSpectrum {
                    spectrum: spec_from(&[100.0, 200.0, 300.0], &[1.0, 2.0, 3.0], i),
                    routes: FacetRoutes { profile_grid: Some(true), profile_span_trimmed: trimmed(calls.get(), i) },
                })
            })
            .unwrap();
            index_metadata(&out)["transformations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        assert!(declared("no-pad", &|_, _| false).is_empty());
        // The probes are fetched first (calls 1..=6); a pad only they had is not in the archive.
        assert!(declared("probes-only", &|call, _| call <= 6).is_empty());
        assert_eq!(declared("padded", &|call, i| call > 6 && i == 1), ["shimadzu:span-trim"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A reader's own counts (the `--bruker-sdk` TDF and Waters frame re-sorts, the Waters SONAR
    /// sums) are declared from their growth over the written spectra: counts during the six schema
    /// probes do not count, and each counter declares only its own entry. The counters here are the
    /// test's own; the Waters lane's wiring of its two (MassLynxRaw.dll only) is pinned as source
    /// text in `tests/contract_strings.rs`, `waters_counted_entries_pinned`.
    #[test]
    fn reader_counters_count_written_spectra_only() {
        use super::{convert_vendor_reader_tallied, VendorHints};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = scratch("reader-counters");
        const LEN: usize = 20;
        // `bump(call, index)` names the counter a reader call adds to, if any: 0 is `sort-by-mz`,
        // 1 is `waters:sonar-summed`.
        let declared = |name: &str, bump: &dyn Fn(usize, usize) -> Option<usize>| -> Vec<String> {
            let counters = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
            let calls = std::cell::Cell::new(0usize);
            let out = dir.join(format!("{name}.mzpeak"));
            let hints = VendorHints {
                counters: vec![("sort-by-mz", counters[0].clone()), ("waters:sonar-summed", counters[1].clone())],
                ..VendorHints::default()
            };
            convert_vendor_reader_tallied(std::path::Path::new(TINY), &out, None, 1, None, false, hints, LEN, |i| {
                calls.set(calls.get() + 1);
                if let Some(k) = bump(calls.get(), i) {
                    counters[k].fetch_add(1, Ordering::Relaxed);
                }
                Ok(spec_from(&[100.0, 200.0, 300.0], &[1.0, 2.0, 3.0], i))
            })
            .unwrap();
            index_metadata(&out)["transformations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        // The probes are fetched first (calls 1..=6, indices 0, 3, …, 15), and both counters grow there.
        assert!(declared("probes-only", &|call, _| (call <= 6).then_some(call % 2)).is_empty());
        // Indices 1 and 2 are never probed (stride 3) and are always written.
        assert_eq!(declared("re-sorted", &|call, i| (call > 6 && i == 1).then_some(0)), ["sort-by-mz"]);
        assert_eq!(declared("sonar-summed", &|call, i| (call > 6 && i == 2).then_some(1)), ["waters:sonar-summed"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `sort-by-time` on the vendor-reader lanes: the TIC and base-peak traces are synthesized in
    /// spectrum order, so a run whose MS1 start times go backwards hands the writer chromatograms out
    /// of time order, and its backstop re-sorts them. The seam reads the writer's tallies after
    /// `finish_chromatograms`; read before it, the entry is lost. The same run in time order declares
    /// nothing. Until now only the mzML lane (the tiny fixture) and the writer seam pinned the entry.
    #[test]
    fn vendor_reader_declares_the_time_re_sort_of_its_synthesized_chromatograms() {
        use super::{convert_vendor_reader_tallied, VendorHints};

        let dir = scratch("vendor-sort-by-time");
        const LEN: usize = 8;
        let declared = |name: &str, minutes: &dyn Fn(usize) -> f64| -> Vec<String> {
            let out = dir.join(format!("{name}.mzpeak"));
            convert_vendor_reader_tallied(std::path::Path::new(TINY), &out, None, 1, None, true, VendorHints::default(), LEN, |i| {
                let mut s = spec_from(&[100.0, 200.0, 300.0], &[1.0, 2.0, 3.0], i);
                s.description_mut().ms_level = 1;
                s.description_mut().acquisition.first_scan_mut().unwrap().start_time = minutes(i);
                Ok(s)
            })
            .unwrap();
            index_metadata(&out)["transformations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        assert!(declared("in-order", &|i| i as f64).is_empty());
        // Spectrum 2 started before spectrum 1: the traces arrive as 0, 1, 0.5, 3, … minutes.
        assert_eq!(declared("out-of-order", &|i| if i == 2 { 0.5 } else { i as f64 }), ["sort-by-time"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The `--agilent-grid` declarations follow the reader's counts: zero samples or all-zero scans
    /// dropped, intensities Float32 rounds; a truncated MSProfile.bin marks the archive partial
    /// unless a cap stopped the run first. The lane needs a decodable profile `.d`, which no
    /// committed fixture is, so its pure parts are pinned here.
    #[test]
    fn agilent_grid_declares_what_its_reader_counted() {
        use super::{agilent_grid_transformations, agilent_truncation_marker, intensities_as_f32};
        assert!(agilent_grid_transformations(0, 0, 0).is_empty());
        assert_eq!(agilent_grid_transformations(12, 0, 0), ["agilent:drop-zero-samples"]);
        assert_eq!(agilent_grid_transformations(0, 1, 3), ["agilent:drop-zero-samples", "agilent:intensity-f32-rounding"]);
        let mut rounded = 0;
        let f = intensities_as_f32(&[1, 1 << 24, (1 << 24) + 1, u32::MAX], &mut rounded);
        assert_eq!(f[1], 16_777_216.0);
        assert_eq!(rounded, 2, "2^24 + 1 and u32::MAX have no exact f32");
        let tail = crate::agilent_profile::SkipTally { truncated_tail: 7, ..Default::default() };
        let (key, block) = agilent_truncation_marker(None, tail, 100, 93).expect("a truncated tail is partial");
        assert_eq!(key, "partial");
        assert_eq!(block["scan_records_not_read"], 7);
        assert_eq!(block["spectra_written"], 93);
        assert!(agilent_truncation_marker(Some(10), tail, 100, 10).is_none(), "a capped run keeps the cap's marker");
        // A cap above what the file holds stopped nothing: its truncated tail is partial all the same.
        let (_, block) = agilent_truncation_marker(Some(1_000_000), tail, 100, 93).expect("a cap that did not bite");
        assert_eq!(block["scan_records_not_read"], 7);
        assert!(agilent_truncation_marker(None, crate::agilent_profile::SkipTally::default(), 100, 100).is_none());
    }

    /// M34 on the archive: nothing in `mzpeak_index.json` names the converting machine's
    /// filesystem — not the scratch directory the conversion ran in, not a home directory.
    #[test]
    fn index_carries_no_operator_paths() {
        let dir = scratch("no-paths");
        // A copy under a path with the two shapes the readers leak: an absolute directory that the
        // Thermo reader would put in `location`, and a stem the TDF reader would put in `run.id`.
        let input = dir.join("leaky-input.mzML");
        fs::copy(TINY, &input).unwrap();
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![input.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let mut zip = zip::ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
        let mut text = String::new();
        zip.by_name("mzpeak_index.json").unwrap().read_to_string(&mut text).unwrap();
        let dir_text = dir.to_string_lossy();
        assert!(!text.contains(dir_text.as_ref()), "the scratch directory leaked into the index");
        assert!(!text.contains("/Users/") && !text.contains("/home/"), "a home directory leaked into the index");
        for sf in index_metadata(&out)["file_description"]["source_files"].as_array().unwrap() {
            assert_eq!(sf["location"].as_str(), Some("file://"), "{sf}");
        }
        // The raw-text checks above are blind to a WINDOWS path: JSON escapes its backslashes
        // (`C:\\Users\\…`), so neither the scratch directory nor a home directory matches the text.
        // Walk the decoded strings and refuse any backslash or drive letter — the fixture itself
        // carries `file://F:/data/Exp01` and `file://C:/settings/`, which must not travel either.
        fn strings<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a str>) {
            match v {
                serde_json::Value::String(s) => out.push(s),
                serde_json::Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
                serde_json::Value::Object(o) => o.iter().for_each(|(k, x)| {
                    out.push(k);
                    strings(x, out)
                }),
                _ => {}
            }
        }
        let index: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut decoded = Vec::new();
        strings(&index, &mut decoded);
        let dir_slashed = dir_text.replace('\\', "/");
        for s in decoded {
            let b = s.as_bytes();
            let drive = (0..b.len().saturating_sub(2)).any(|i| {
                b[i].is_ascii_alphabetic()
                    && b[i + 1] == b':'
                    && matches!(b[i + 2], b'\\' | b'/')
                    && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
            });
            assert!(
                !s.contains('\\') && !drive && !s.contains(dir_text.as_ref()) && !s.contains(&dir_slashed),
                "an operator path leaked into the index: {s:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// One reading for every boolean lever: unset is `None`, the documented "off" spellings are
    /// `Some(false)`, anything else is `Some(true)`. Uses names no production lever reads, since
    /// the environment is process-global and the tests run in parallel.
    #[test]
    fn env_flag_is_three_way() {
        let name = "MZPC_TEST_ENV_FLAG_A1";
        unsafe { std::env::remove_var(name) };
        assert_eq!(env_flag(name), None, "unset");
        for off in ["", "0", "false", "FALSE", "no", " 0 "] {
            unsafe { std::env::set_var(name, off) };
            assert_eq!(env_flag(name), Some(false), "{off:?} must read as set-but-off");
        }
        for on in ["1", "true", "yes", "anything", "00"] {
            unsafe { std::env::set_var(name, on) };
            assert_eq!(env_flag(name), Some(true), "{on:?} must read as on");
        }
        unsafe { std::env::remove_var(name) };
    }

    /// `MZPC_DUMP_IM_TABLE` with `--output`: refuse, name the variable, write nothing. Set-but-empty
    /// is OFF and the conversion proceeds — the old `var_os().is_some()` read swallowed it.
    #[test]
    fn dump_lever_with_output_bails_and_writes_nothing() {
        let dir = scratch("dump");
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[("MZPC_DUMP_IM_TABLE", "1")]);
        assert!(!ok, "must exit non-zero, stderr: {err}");
        assert!(err.contains("MZPC_DUMP_IM_TABLE"), "must name the variable: {err}");
        assert!(err.contains("NO archive"), "must say no archive is written: {err}");
        assert!(!out.exists(), "nothing may be written");

        let (ok, _, err) = run_bin(&args, &[("MZPC_DUMP_IM_TABLE", "")]);
        assert!(ok, "set-but-empty is off; the conversion must run: {err}");
        assert!(out.exists());
    }

    /// `-q` given → no INFO whatever RUST_LOG says; `-v` given → debug logs whatever RUST_LOG says;
    /// neither → RUST_LOG applies.
    #[test]
    fn explicit_verbosity_flags_win_over_rust_log() {
        let dir = scratch("log");
        let out = dir.join("out.mzpeak");
        let base: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];

        let mut quiet = base.clone();
        quiet.push("-q".as_ref());
        let (ok, _, err) = run_bin(&quiet, &[("RUST_LOG", "info")]);
        assert!(ok, "{err}");
        assert!(!err.contains("INFO"), "-q must silence INFO even under RUST_LOG=info: {err}");

        let mut verbose = base.clone();
        verbose.push("-v".as_ref());
        let (ok, _, err) = run_bin(&verbose, &[("RUST_LOG", "error")]);
        assert!(ok, "{err}");
        assert!(err.contains("INFO") || err.contains("DEBUG"), "-v must win over RUST_LOG=error: {err}");

        let (ok, _, err) = run_bin(&base, &[("RUST_LOG", "error")]);
        assert!(ok, "{err}");
        assert!(!err.contains("INFO"), "with no flag RUST_LOG must still apply: {err}");
    }

    /// A capped conversion says so INSIDE the archive, not only on stderr.
    #[test]
    fn max_spectra_cap_writes_partial_marker() {
        let dir = scratch("cap");
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[("MZPC_MAX_SPECTRA", "2")]);
        assert!(ok, "{err}");
        let partial = &index_metadata(&out)["partial"];
        assert_eq!(partial["partial"], serde_json::json!(true), "{partial}");
        assert_eq!(partial["max_spectra"], serde_json::json!(2));
        assert_eq!(partial["source_declared"], serde_json::json!(4), "tiny declares 4 spectra");
        assert_eq!(partial["spectra_written"], serde_json::json!(2));

        // A cap that does not bite leaves no marker: the archive IS complete.
        let (ok, _, err) = run_bin(&args, &[("MZPC_MAX_SPECTRA", "100")]);
        assert!(ok, "{err}");
        assert!(index_metadata(&out).get("partial").is_none(), "no marker when the cap did not bite");
    }

    /// The six keys `--config` promised and rejected, and `sample`, which arrived later and was
    /// rejected the same way: accepted, and merged CLI-over-config.
    #[test]
    fn file_config_accepts_the_six_promised_keys() {
        let dir = scratch("cfg");
        let cfg = dir.join("c.yaml");
        fs::write(
            &cfg,
            "representation: profile\nrt: 1-2\nms_level: [1, 2]\ndrop_aux: ['vendor*']\nverbose: 2\nquiet: false\nsample: 2\n",
        )
        .unwrap();
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--config", cfg.to_str().unwrap()]).unwrap();
        let s = Settings::resolve(&cli).unwrap();
        assert_eq!(s.representation, super::RepresentationArg::Profile);
        assert_eq!(s.rt.as_deref(), Some("1-2"));
        assert_eq!(s.ms_level, vec![1, 2]);
        assert_eq!(s.drop_aux, vec!["vendor*".to_string()]);
        assert_eq!(s.verbose, 2);
        assert!(!s.quiet);
        assert_eq!(s.sample, Some(2));
        assert!(!s.given.contains(&"--sample"), "config values must not count as given: {:?}", s.given);
        // A config value is a standing default, not this run's intent — it must NOT count as given
        // (see `Settings::resolve`), or a profile would trip the honoured-flags refusals.
        assert!(!s.given.contains(&"--representation"), "config values must not count as given: {:?}", s.given);

        // The command line wins over the file.
        let cli = Cli::try_parse_from([
            "mzpeak-convert", TINY, "--config", cfg.to_str().unwrap(),
            "--representation", "centroid", "--rt", "3-4", "--ms-level", "3", "-v", "--sample", "3",
        ])
        .unwrap();
        let s = Settings::resolve(&cli).unwrap();
        assert_eq!(s.representation, super::RepresentationArg::Centroid);
        assert_eq!(s.rt.as_deref(), Some("3-4"));
        assert_eq!(s.ms_level, vec![3]);
        assert_eq!(s.verbose, 1);
        assert_eq!(s.sample, Some(3));
        assert!(s.given.contains(&"--sample"), "a command-line --sample is given like every option: {:?}", s.given);

        // clap refuses `--sample 0`; the config file must not turn it into sample 1.
        fs::write(&cfg, "sample: 0\n").unwrap();
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--config", cfg.to_str().unwrap()]).unwrap();
        assert!(Settings::resolve(&cli).is_err(), "sample: 0 must be refused");

        // A config `quiet: true` is honoured when the command line says nothing.
        fs::write(&cfg, "quiet: true\n").unwrap();
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--config", cfg.to_str().unwrap()]).unwrap();
        assert!(Settings::resolve(&cli).unwrap().quiet);
    }

    /// The output format comes from the `-o` extension, and a name that states neither format is
    /// refused unless `--to` (or the config's `to`) says what to write. Through 0.16.0 every such
    /// name — `run.imzML`, `run.mzXML`, a typo, none at all — got a ZIP archive, exit 0.
    #[test]
    fn an_output_extension_that_names_no_format_is_refused() {
        use super::{OutputFormat, infer_output_format};
        let infer = |name: &str| infer_output_format(std::path::Path::new(name)).map_err(|e| format!("{e:#}"));
        for name in ["a.mzpeak", "a.MZPEAK", "dir.d/a.b.mzPeak", "a.mzML.mzpeak"] {
            assert_eq!(infer(name), Ok(OutputFormat::Mzpeak), "{name}");
        }
        for name in ["a.mzML", "a.mzml", "a.MZML", "a.mzML.gz", "a.mzml.GZ", "a.mzpeak.mzML"] {
            assert_eq!(infer(name), Ok(OutputFormat::Mzml), "{name}");
        }
        for name in ["a.imzML", "a.ibd", "a.mzXML", "a.mgf", "a.foo", "a", "a.gz", "a.mzpeak.gz", "a.mzpeak.tmp", "a.mzML.tmp", "a.zip", ".mzpeak"] {
            let err = infer(name).expect_err(name);
            assert!(err.contains("`.mzpeak`") && err.contains("`.mzML`") && err.contains("--to mzpeak|mzml"), "{name}: {err}");
            assert!(err.starts_with(&format!("-o {name}: ")), "{name}: {err}");
        }
        assert!(infer("a.imzML").unwrap_err().contains("`.imzML` names neither format this tool writes (imzML is read, not written)"));
        assert!(infer("a").unwrap_err().contains("a name without an extension states neither format"));
        assert!(infer("a.mzpeak.gz").unwrap_err().contains("`.mzpeak.gz` names neither format"));

        // Settings: refused without a format, accepted with `--to` or the config's `to`; nothing is
        // inferred, and so nothing refused, when no output is asked for.
        let resolve = |args: &[&str]| {
            let cli = Cli::try_parse_from(["mzpeak-convert", TINY].iter().chain(args)).unwrap();
            Settings::resolve(&cli).map(|s| s.output_format).map_err(|e| format!("{e:#}"))
        };
        assert!(resolve(&["-o", "x.imzML"]).unwrap_err().contains("names neither format"));
        assert!(resolve(&["-o", "x"]).is_err());
        assert_eq!(resolve(&["-o", "x.imzML", "--to", "mzpeak"]), Ok(OutputFormat::Mzpeak));
        assert_eq!(resolve(&["-o", "x.dat", "--to", "mzml"]), Ok(OutputFormat::Mzml));
        assert_eq!(resolve(&["-o", "x.mzML", "--to", "mzpeak"]), Ok(OutputFormat::Mzpeak), "--to wins over the extension, as before");
        assert_eq!(resolve(&[]), Ok(OutputFormat::Mzpeak));
        let dir = scratch("out-ext");
        let cfg = dir.join("c.yaml");
        fs::write(&cfg, "to: mzml\n").unwrap();
        assert_eq!(resolve(&["-o", "x.foo", "--config", cfg.to_str().unwrap()]), Ok(OutputFormat::Mzml));
        fs::write(&cfg, "output: x.foo\n").unwrap();
        assert!(resolve(&["--config", cfg.to_str().unwrap()]).is_err(), "a config-file output is held to the same rule");

        // The binary: exit 1, the message, and no file under the refused name or its temporaries.
        for name in ["x.imzML", "x.foo", "x"] {
            let out = dir.join(name);
            let (ok, _, err) = run_bin(&[TINY.as_ref(), "-o".as_ref(), out.as_os_str()], &[]);
            assert!(!ok && (err.contains("names neither format") || err.contains("states neither format")), "{name}: {err}");
            let left: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != "c.yaml").collect();
            assert!(left.is_empty(), "{name}: {left:?}");
        }
        // `--to` writes what it says under the name given.
        let out = dir.join("x.imzML");
        let (ok, _, err) = run_bin(&[TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--to".as_ref(), "mzpeak".as_ref()], &[]);
        assert!(ok, "{err}");
        assert_eq!(&fs::read(&out).unwrap()[..4], b"PK\x03\x04");
        let _ = fs::remove_dir_all(&dir);
    }

    /// ProteoWizard's `_xHHHH_` escapes come off on copy: `run.id`, and the software ids with every
    /// reference to them still resolving. pwiz escapes each byte of a non-ASCII name's UTF-8, so a
    /// run of byte escapes decodes as UTF-8, and stays as written when it is not UTF-8. What only
    /// looks like an escape stays as written.
    #[test]
    fn pwiz_escaped_ids_are_decoded() {
        use mzdata::meta::{DataProcessing, InstrumentConfiguration, ProcessingMethod, Software};
        let mut w = mzdata::io::mzml::MzMLWriter::new(std::io::sink());
        w.run_description_mut().unwrap().id = Some("_x0032_0090101_x0020_-_x0020_run".into());
        w.softwares_mut().push(Software { id: "MassLynx_x0020_software".into(), ..Default::default() });
        let method = ProcessingMethod { software_reference: "MassLynx_x0020_software".into(), ..Default::default() };
        w.data_processings_mut().push(DataProcessing { id: "dp".into(), methods: vec![method] });
        w.instrument_configurations_mut()
            .insert(0, InstrumentConfiguration { software_reference: "MassLynx_x0020_software".into(), ..Default::default() });
        super::decode_pwiz_ids(&mut w);
        assert_eq!(w.run_description().unwrap().id.as_deref(), Some("20090101 - run"));
        assert_eq!(w.softwares()[0].id, "MassLynx software");
        assert_eq!(w.data_processings()[0].methods[0].software_reference, "MassLynx software");
        assert_eq!(w.instrument_configurations()[&0].software_reference, "MassLynx software");

        use super::pwiz_id::decode;
        // The run id of pwiz-examples' Shimadzu `20140312_六mix_column_1 (scheduled) 一个试.mzML`.
        assert_eq!(
            decode(
                "_x0032_0140312__x00e5__x0085__x00ad_mix_column_1_x0020__x0028_scheduled_x0029__x0020_\
                 _x00e4__x00b8__x0080__x00e4__x00b8__x00aa__x00e8__x00af__x0095_"
            ),
            "20140312_六mix_column_1 (scheduled) 一个试"
        );
        // A byte that is not UTF-8 (a Latin-1 ü) stays escaped; an escape above a byte is its character.
        assert_eq!(decode("M_x00fc_ller_x0020_1"), "M_x00fc_ller 1");
        assert_eq!(decode("_x516D_mix"), "六mix");
        for kept in ["a_x00zz_b", "_x0041", "x_x_", "scan=19", "", "_xD800_", "_x00e5__x0085_"] {
            assert_eq!(decode(kept), kept);
        }
    }

    /// Only ids read from an mzML or imzML are ProteoWizard's escaped names. The Thermo reader names
    /// the run after the file, so a stem that merely looks escaped is kept as it is.
    #[test]
    fn a_thermo_run_named_like_an_escape_keeps_its_stem() {
        let dir = scratch("thermo-stem");
        let input = dir.join("small_x0041_.RAW");
        fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/small.RAW"), &input).unwrap();
        let archive = dir.join("small.mzpeak");
        let args: Vec<&std::ffi::OsStr> = vec![input.as_os_str(), "-o".as_ref(), archive.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[("MZPC_MAX_SPECTRA", "2")]);
        assert!(ok, "{err}");
        assert_eq!(index_metadata(&archive)["run"]["id"], serde_json::json!("small_x0041_"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// End to end on the mzML lane: the archive holds the decoded ids, while `-o x.mzML` keeps
    /// ProteoWizard's escaped ones, which an mzML id (an XML name) needs.
    #[test]
    fn mzml_lane_archive_decodes_pwiz_ids_and_mzml_export_keeps_them() {
        let dir = scratch("pwiz-ids");
        let src = fs::read(TINY).unwrap();
        let text = String::from_utf8_lossy(&src).replace(r#"id="CompassXtract""#, r#"id="Compass_x0020_Xtract""#)
            .replace(r#"softwareRef="CompassXtract""#, r#"softwareRef="Compass_x0020_Xtract""#);
        assert!(src.is_ascii(), "the fixture must stay byte-for-byte after the lossy round trip");
        let input = dir.join("escaped.mzML");
        fs::write(&input, text).unwrap();

        let archive = dir.join("escaped.mzpeak");
        let args: Vec<&std::ffi::OsStr> = vec![input.as_os_str(), "-o".as_ref(), archive.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let md = index_metadata(&archive);
        assert_eq!(md["run"]["id"], serde_json::json!("Experiment 1"), "{}", md["run"]);
        let software: Vec<&str> = md["software_list"].as_array().unwrap().iter().filter_map(|s| s["id"].as_str()).collect();
        assert!(software.contains(&"Compass Xtract"), "{software:?}");
        let refs: Vec<&str> = md["data_processing_method_list"].as_array().unwrap().iter()
            .flat_map(|dp| dp["methods"].as_array().unwrap().iter().filter_map(|m| m["software_reference"].as_str()))
            .collect();
        assert!(refs.contains(&"Compass Xtract") && !refs.contains(&"Compass_x0020_Xtract"), "{refs:?}");

        let mzml = dir.join("escaped.mzML.out.mzML");
        let args: Vec<&std::ffi::OsStr> = vec![input.as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let xml = fs::read_to_string(&mzml).unwrap();
        // Decoded for the reference check and escaped again on the way out: the run's id and the
        // software ids are the source's.
        assert!(
            xml.contains(r#"<software id="Compass_x0020_Xtract""#) && xml.contains(r#"softwareRef="Compass_x0020_Xtract""#),
            "mzML software ids must stay escaped"
        );
        assert!(xml.contains(r#"<run id="Experiment_x0020_1" "#), "the run's own id, escaped");
        assert!(!xml.contains("Compass Xtract") && !xml.contains("Experiment 1"), "nothing decoded reaches the mzML");
    }

    /// `--sample` is given like every option, and on anything but a SciEX `.wiff` it is inert: warned
    /// about, and the run goes on. It used to be taken without a word on every input.
    #[test]
    fn sample_is_warned_inert_off_a_wiff() {
        let dir = scratch("sample-inert");
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--sample".as_ref(), "2".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok && err.contains("--sample is inert"), "{err}");
    }

    /// The honoured-flags table is checked against what was GIVEN: a default is never refused,
    /// and the lane that honours everything refuses nothing.
    #[test]
    fn unsupported_flags_are_checked_against_given_only() {
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY]).unwrap();
        let s = Settings::resolve(&cli).unwrap();
        for lane in [Lane::Filter, Lane::FilterToMzml, Lane::MzmlExport, Lane::ImsCompact, Lane::VendorReader] {
            assert!(refuse_unsupported_flags(lane, &s).is_ok(), "defaults only: {lane:?} must pass");
        }
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--zstd-level", "5", "--sdrf", "s.tsv"]).unwrap();
        let s = Settings::resolve(&cli).unwrap();
        assert!(refuse_unsupported_flags(Lane::Standard, &s).is_ok(), "the standard lane honours both");
        // The filter lane WARNS about the inert `--zstd-level` and proceeds: nothing is dropped there.
        assert!(refuse_unsupported_flags(Lane::Filter, &s).is_ok(), "filter: inert flag is a warning, not a refusal");
        assert!(super::inert_flags_for(Lane::Filter).contains(&"--zstd-level"), "…but it is still LISTED, so the warning fires");
        let e = refuse_unsupported_flags(Lane::ImsCompact, &s).unwrap_err().to_string();
        assert!(e.contains("--sdrf") && !e.contains("--zstd-level"), "ims-compact drops sdrf, honours zstd: {e}");

        // A value from a CONFIG FILE is a standing default, not this run's intent: it must not count
        // as given, or a profile carrying `zstd_level` would trip every lane that cannot use it.
        let dir = scratch("given-config");
        let cfg = dir.join("profile.yaml");
        fs::write(&cfg, "zstd_level: 5\nsdrf: s.tsv\n").unwrap();
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--config", cfg.to_str().unwrap()]).unwrap();
        let s = Settings::resolve(&cli).unwrap();
        assert!(s.given.is_empty(), "config-file values must not be 'given': {:?}", s.given);
        assert_eq!(s.zstd_level, 5, "…while still taking effect as the default");
        assert!(refuse_unsupported_flags(Lane::ImsCompact, &s).is_ok(), "a profile's sdrf must not refuse a lane");
    }

    /// `--lossless` is the point layout with zero runs kept and no m/z grid, from the command line
    /// or the config file; a setting that asks for the opposite is refused where it is resolved;
    /// and the lane tables hold `--keep-zero-runs` where a lane cannot honour it (refused on
    /// `--agilent-grid`, whose reader drops the zeros itself; inert where nothing is masked) and
    /// nowhere else. `--lossless` passes the standard lane only, config value included.
    #[test]
    fn lossless_and_keep_zero_runs_resolve_and_meet_the_lane_tables() {
        let resolve = |args: &[&str]| {
            let argv: Vec<&str> = ["mzpeak-convert", TINY].into_iter().chain(args.iter().copied()).collect();
            Settings::resolve(&Cli::try_parse_from(argv).unwrap())
        };
        let s = resolve(&[]).unwrap();
        assert!(!s.lossless && !s.keep_zero_runs && s.layout == super::Layout::Chunked && !s.no_numpress && s.tof_grid.is_none());
        let s = resolve(&["--keep-zero-runs"]).unwrap();
        assert!(s.keep_zero_runs && !s.lossless && s.layout == super::Layout::Chunked && s.given.contains(&"--keep-zero-runs"));

        let dir = scratch("lossless-cfg");
        let cfg = dir.join("c.yaml");
        fs::write(&cfg, "lossless: true\n").unwrap();
        for s in [resolve(&["--lossless"]).unwrap(), resolve(&["--config", cfg.to_str().unwrap()]).unwrap()] {
            assert!(s.lossless && s.keep_zero_runs && s.no_numpress && s.no_mz_lattice);
            assert_eq!((s.layout, s.tof_grid), (super::Layout::Point, Some(super::TofGridMode::Off)));
            assert!(refuse_unsupported_flags(Lane::Standard, &s).is_ok());
            for lane in [Lane::Filter, Lane::FilterToMzml, Lane::AgilentGrid, Lane::ViaMsconvert, Lane::SdkImsCompact, Lane::BrukerSdk, Lane::ImsCompact, Lane::VendorReader] {
                let e = refuse_unsupported_flags(lane, &s).unwrap_err().to_string();
                assert!(e.contains("--lossless is not available on"), "{lane:?}: {e}");
            }
        }
        fs::write(&cfg, "keep_zero_runs: true\ntof_grid: on\n").unwrap();
        assert!(resolve(&["--config", cfg.to_str().unwrap()]).unwrap().keep_zero_runs);
        for (args, what) in [
            (&["--lossless", "--layout", "chunked"][..], "--layout chunked"),
            (&["--lossless", "--tof-grid", "on"][..], "--tof-grid auto|on"),
            (&["--lossless", "--agilent-grid"][..], "--agilent-grid"),
            (&["--lossless", "--to", "mzml"][..], "an mzML output"),
            (&["--lossless", "--config", cfg.to_str().unwrap()][..], "--tof-grid auto|on"),
        ] {
            let e = resolve(args).err().unwrap_or_else(|| panic!("{args:?} resolved")).to_string();
            assert!(e.contains("--lossless conflicts with") && e.contains(what), "{args:?}: {e}");
        }
        assert!(resolve(&["--lossless", "--layout", "point", "--tof-grid", "off", "--no-numpress"]).is_ok());
        // A cap on the spectra written, biting or not.
        assert!(super::lossless_refuses_a_cap(None).is_ok());
        let e = super::lossless_refuses_a_cap(Some(3)).unwrap_err().to_string();
        assert!(e.contains("--lossless conflicts with MZPC_MAX_SPECTRA=3"), "{e}");

        let flag = "--keep-zero-runs";
        assert!(super::dropped_flags_for(Lane::AgilentGrid).contains(&flag));
        for lane in [Lane::Filter, Lane::FilterToMzml, Lane::MzmlExport, Lane::SdkImsCompact, Lane::ImsCompact] {
            assert!(super::inert_flags_for(lane).contains(&flag) && !super::dropped_flags_for(lane).contains(&flag), "{lane:?}");
        }
        for lane in [Lane::Standard, Lane::ViaMsconvert, Lane::VendorReader, Lane::BrukerSdk] {
            assert!(!super::inert_flags_for(lane).contains(&flag) && !super::dropped_flags_for(lane).contains(&flag), "{lane:?} honours it");
        }
        // `--pixel-size` sizes an imaging grid: refused by every lane that writes none (the two SDK
        // lanes mark no MALDI run imaging — through this unit's first cut they took the flag and
        // exited 0 — the Agilent grid, the two mzML outputs); the rest honour it or refuse it at
        // run time, on the run that turns out not to be imaging.
        let flag = "--pixel-size";
        for lane in [Lane::AgilentGrid, Lane::SdkImsCompact, Lane::BrukerSdk, Lane::FilterToMzml, Lane::MzmlExport] {
            assert!(super::dropped_flags_for(lane).contains(&flag), "{lane:?}");
        }
        for lane in [Lane::Filter, Lane::Standard, Lane::ViaMsconvert, Lane::ImsCompact, Lane::VendorReader] {
            assert!(!super::dropped_flags_for(lane).contains(&flag) && !super::inert_flags_for(lane).contains(&flag), "{lane:?} honours it");
        }
    }

    /// Every lane refusing `--image` names a remedy that works: the second run on the archive, which
    /// takes an image into an imaging archive only (tests/filter_lane.rs), or none where the run
    /// cannot be imaging. They used to prescribe `--image` on any archive, when the filter lane
    /// refused it on every one.
    #[test]
    fn image_refusals_name_a_remedy_that_works() {
        for lane in [Lane::AgilentGrid, Lane::SdkImsCompact, Lane::BrukerSdk, Lane::ImsCompact, Lane::VendorReader] {
            assert!(super::dropped_flags_for(lane).contains(&"--image"), "{lane:?}");
            let (_, remedy) = lane.describe();
            let second_run = remedy.contains("-o with.mzpeak --image … --sdrf …`");
            assert!(second_run == remedy.contains("--image only when the archive is imaging"), "{lane:?}: {remedy}");
            assert!(second_run || remedy.contains("an image cannot"), "{lane:?}: {remedy}");
        }
    }

    /// `--ims-chunked` shapes only the timsTOF ims-compact archive. When that lane falls back to the
    /// mzdata (standard) lane on a TDF timsrust cannot decompress, it re-checks the flags against
    /// the standard lane, which lists it as inert: a warning, not a refusal, and not silence.
    #[test]
    fn ims_chunked_is_inert_on_the_standard_lane() {
        let cli = Cli::try_parse_from(["mzpeak-convert", TINY, "--ims-chunked"]).unwrap();
        let s = Settings::resolve(&cli).unwrap();
        assert!(super::inert_flags_for(Lane::Standard).contains(&"--ims-chunked"), "not listed, so never warned");
        assert!(refuse_unsupported_flags(Lane::Standard, &s).is_ok(), "inert is a warning, not a refusal");

        let dir = scratch("ims-chunked-standard");
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> =
            vec![TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--ims-chunked".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok && err.contains("--ims-chunked is inert on the standard lane"), "{err}");
    }

    /// End to end: a combination that would DROP user data exits non-zero with the flag named and
    /// the output is not written; a merely inert flag on the filter lane warns and proceeds.
    #[test]
    fn unsupported_flag_combination_is_refused_by_the_binary() {
        let dir = scratch("refuse");
        let sdrf = dir.join("s.tsv");
        fs::write(&sdrf, "source name\tcharacteristics[organism]\nrun1\thuman\n").unwrap();
        // `--to mzml` cannot embed an SDRF.
        let out = dir.join("out.mzML");
        let args: Vec<&std::ffi::OsStr> = vec![
            TINY.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--sdrf".as_ref(), sdrf.as_os_str(),
        ];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(!ok && err.contains("--sdrf") && err.contains("--to mzml"), "{err}");
        assert!(!out.exists());

        // The filter lane re-packs members verbatim, so `--zstd-level` is INERT there — nothing the
        // user asked for is lost, so this is a warning and the run goes on (refusing would punish a
        // shared invocation for a flag that could not have changed the output).
        let archive = dir.join("a.mzpeak");
        let args: Vec<&std::ffi::OsStr> = vec![TINY.as_ref(), "-o".as_ref(), archive.as_os_str(), "--force".as_ref()];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let filtered = dir.join("f.mzpeak");
        let args: Vec<&std::ffi::OsStr> = vec![
            archive.as_os_str(), "-o".as_ref(), filtered.as_os_str(), "--force".as_ref(), "--zstd-level".as_ref(), "5".as_ref(),
        ];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok && err.contains("--zstd-level") && err.contains("inert"), "{err}");
        assert!(filtered.exists());

        // …while the same lane DOES honour `--sdrf` (the remedy the refusals point at).
        let args: Vec<&std::ffi::OsStr> = vec![
            archive.as_os_str(), "-o".as_ref(), filtered.as_os_str(), "--force".as_ref(), "--sdrf".as_ref(), sdrf.as_os_str(),
        ];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        assert!(zip_members(&filtered).iter().any(|m| m == "sample_metadata/sdrf.tsv"));
    }

    /// The mzML TOF-grid sub-path used to drop `--sdrf` (and `--image`) with exit 0 — the same
    /// command kept or lost the SDRF depending on whether the grid fit passed. Runs on the committed
    /// SWATH centroid mzML, the ProteoWizard example whose fit is known to pass.
    #[test]
    fn tof_grid_subpath_embeds_sdrf() {
        let src = std::path::PathBuf::from(SWATH_GZ);
        let dir = scratch("tofgrid");
        let sdrf = dir.join("s.tsv");
        fs::write(&sdrf, "source name\tcharacteristics[organism]\nrun1\thuman\n").unwrap();
        let out = dir.join("out.mzpeak");
        let args: Vec<&std::ffi::OsStr> = vec![
            src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(),
            "--tof-grid".as_ref(), "on".as_ref(), "--sdrf".as_ref(), sdrf.as_os_str(),
        ];
        let (ok, _, err) = run_bin(&args, &[]);
        assert!(ok, "{err}");
        let md = index_metadata(&out);
        assert!(
            md["transformations"].as_array().is_some_and(|t| t.iter().any(|e| e.as_str().is_some_and(|e| e.starts_with("tof-grid:")))),
            "the grid sub-path ran: {md}"
        );
        let members = zip_members(&out);
        assert!(
            members.iter().any(|m| m == "sample_metadata/sdrf.tsv"),
            "the TOF-grid finisher must embed the SDRF; members: {members:?}"
        );
        assert!(md.get("sample_metadata").is_some(), "and write its index block");
    }

    /// A Waters-like HDMSe frame: `bins` drift bins sharing one float32 m/z axis of `axis` values,
    /// points sorted by m/z then drift time, whole-number intensities (about half of them zero)
    /// and a per-point drift time, as `waters::WatersReader` hands a frame over.
    fn waters_like_frame(index: usize, axis: usize, bins: usize) -> MultiLayerSpectrum<CentroidPeak, DeconvolutedPeak> {
        let mut seed = (index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as u32
        };
        let (mut mz, mut intensity, mut drift) = (Vec::new(), Vec::new(), Vec::new());
        for k in 0..axis {
            let m = ((20.0 + k as f64 * 0.01).powi(2) as f32) as f64;
            for b in 0..bins {
                if next() % 3 == 0 {
                    mz.push(m);
                    intensity.push(if next() % 2 == 0 { 0.0 } else { (next() % 5000) as f32 });
                    drift.push(b as f32 * 0.03925);
                }
            }
        }
        let mut spec = spec_from(&mz, &intensity, index);
        let mut im = DataArray::wrap(&ArrayType::RawIonMobilityArray, BinaryDataArrayType::Float32, Vec::new());
        im.update_buffer(&drift).unwrap();
        im.unit = mzdata::params::Unit::Millisecond;
        spec.arrays.as_mut().unwrap().add(im);
        spec.description_mut().id = format!("function=1 process=0 scan={}", index + 1);
        spec
    }

    /// The bytes an `encoding_prescan` block measured for the arm it chose in `column`.
    fn chosen_bytes(block: &serde_json::Value, column: &str) -> (u64, u64) {
        let measured = block["measured_bytes"][column].as_object().unwrap();
        let chosen = block["chosen"][column].as_str().unwrap();
        let min = measured.values().map(|v| v.as_u64().unwrap()).min().unwrap();
        (measured[chosen].as_u64().unwrap_or_else(|| panic!("{chosen} not measured: {block:#}")), min)
    }

    /// The WARN lines logged in this test process so far; the first call installs the logger that
    /// records them (no other test installs one). Every test's warnings land here: filter by path.
    fn warnings() -> Vec<String> {
        struct Capture;
        static WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        impl log::Log for Capture {
            fn enabled(&self, m: &log::Metadata) -> bool {
                m.level() <= log::Level::Warn
            }
            fn log(&self, r: &log::Record) {
                if self.enabled(r.metadata()) {
                    WARNINGS.lock().unwrap().push(r.args().to_string());
                }
            }
            fn flush(&self) {}
        }
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            if log::set_logger(&Capture).is_ok() {
                log::set_max_level(log::LevelFilter::Warn);
            }
        });
        WARNINGS.lock().unwrap().clone()
    }

    /// The pre-scan writes a sample once per arm and keeps each column's smallest arm; whatever it
    /// chooses, every m/z, intensity and drift time reads back as written. Its trial archives are
    /// removed without the "removed incomplete" warning a failed conversion gets (review 2026-09-30).
    /// The frames' m/z are 32-bit values, as every Waters value is, so the lossy numpress arm is
    /// not offered (the default rule's first half) and the block says why.
    #[test]
    fn encoding_prescan_keeps_each_columns_smallest_arm_and_the_values() {
        use super::{convert_vendor_reader_tallied, VendorHints};
        use mzpeak_prototyping::MzPeakReader;

        let dir = scratch("prescan");
        let out = dir.join("frames.mzpeak");
        const LEN: usize = 12;
        let frame = |i| waters_like_frame(i, 400, 50);
        let hints = VendorHints { encoding_prescan: true, keep_zero_runs: true, ..VendorHints::default() };
        let numpress = Some(super::ChunkingStrategy::NumpressLinear { chunk_size: 50.0 });
        warnings();
        convert_vendor_reader_tallied(&dir, &out, numpress, 3, None, false, hints, LEN, |i| Ok(frame(i))).unwrap();
        let trials = dir.join("frames.mzpeak.prescan").display().to_string();
        let warned: Vec<_> = warnings().into_iter().filter(|w| w.contains(&trials)).collect();
        assert!(warned.is_empty(), "{warned:?}");

        let block = index_metadata(&out)["encoding_prescan"].clone();
        assert_eq!(block["measured_bytes"]["mz"].as_object().unwrap().len(), 3, "{block:#}");
        assert!(!block["measured_bytes"]["mz"].as_object().unwrap().contains_key("numpress-linear"), "{block:#}");
        assert_eq!(block["numpress_linear_excluded"], super::encoding_prescan::Basis::ThirtyTwoBit.label(), "{block:#}");
        assert_eq!(block["measured_bytes"]["intensity"].as_object().unwrap().len(), 4, "{block:#}");
        assert_eq!(block["measured_bytes"]["ion_mobility"].as_object().unwrap().len(), 3, "{block:#}");
        assert_eq!(block["int32_intensity_eligible"], true);
        for column in ["mz", "intensity", "ion_mobility"] {
            let (chosen, min) = chosen_bytes(&block, column);
            assert_eq!(chosen, min, "{column}: the chosen arm is the smallest: {block:#}");
        }
        assert!(!dir.read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("prescan")), "trial archives are removed");

        let lossless = block["chosen"]["mz"].as_str().unwrap().starts_with("delta");
        let int32 = block["chosen"]["intensity"].as_str().unwrap().starts_with("int32");
        let mut r = MzPeakReader::new(&out).unwrap();
        for i in 0..LEN {
            let want = frame(i);
            let got = r.get_spectrum(i).unwrap();
            let (w, g) = (want.arrays.as_ref().unwrap(), got.arrays.as_ref().unwrap());
            let (wm, gm) = (w.mzs().unwrap(), g.mzs().unwrap());
            assert_eq!(wm.len(), gm.len(), "spectrum {i}");
            if lossless {
                assert_eq!(wm.to_vec(), gm.to_vec(), "spectrum {i}: delta m/z is exact");
            } else {
                assert!(wm.iter().zip(gm.iter()).all(|(a, b)| (a - b).abs() < 1e-4), "spectrum {i}");
            }
            assert_eq!(w.intensities().unwrap().to_vec(), g.intensities().unwrap().to_vec(), "spectrum {i}");
            let im = |a: &BinaryArrayMap| a.get(&ArrayType::RawIonMobilityArray).unwrap().to_f32().unwrap().to_vec();
            assert_eq!(im(w), im(g), "spectrum {i}");
            let dtype = g.get(&ArrayType::IntensityArray).unwrap().dtype;
            assert_eq!(dtype == BinaryDataArrayType::Int32, int32, "spectrum {i}: intensity stored as chosen");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// int32 intensities are chosen from a sample; a later spectrum the sample did not see carries
    /// 1.5. The run is written again with the best float arm, and every value survives.
    #[test]
    fn encoding_prescan_rewrites_with_float_intensities_when_int32_does_not_hold() {
        use super::{convert_vendor_reader_tallied, VendorHints};
        use mzpeak_prototyping::MzPeakReader;

        let dir = scratch("prescan-fallback");
        let out = dir.join("scans.mzpeak");
        // 300 spectra: the sample takes up to 64 from each quarter (0–63, 75–138, …) and the probes
        // every 50th, so spectrum 70 is seen by neither.
        const LEN: usize = 300;
        const ODD: usize = 70;
        let scan = |i: usize| {
            let mz: Vec<f64> = (0..400).map(|k| ((20.0 + k as f64 * 0.01).powi(2) as f32) as f64).collect();
            let intensity: Vec<f32> = (0..400)
                .map(|k| if i == ODD && k == 7 { 1.5 } else { (((i * 7919 + k * 104_729) % 20_011) * 97) as f32 })
                .collect();
            spec_from(&mz, &intensity, i)
        };
        let hints = VendorHints { encoding_prescan: true, ..VendorHints::default() };
        let delta = Some(super::ChunkingStrategy::Delta { chunk_size: 50.0 });
        convert_vendor_reader_tallied(&dir, &out, delta, 3, None, false, hints, LEN, |i| Ok(scan(i))).unwrap();

        let block = index_metadata(&out)["encoding_prescan"].clone();
        assert_eq!(block["int32_intensity_eligible"], true, "{block:#}");
        assert!(block["measured_bytes"]["intensity"].as_object().unwrap().keys().all(|k| !k.contains("numpress")));
        assert_eq!(block["int32_fallback"]["spectrum_index"], ODD, "the pre-scan chose int32, then met spectrum {ODD}: {block:#}");
        assert!(block["chosen"]["intensity"].as_str().unwrap().starts_with("float32"), "{block:#}");
        assert!(!block["measured_bytes"]["mz"].as_object().unwrap().contains_key("numpress-linear"), "--no-numpress keeps numpress out");

        let mut r = MzPeakReader::new(&out).unwrap();
        for i in 0..LEN {
            let got = r.get_spectrum(i).unwrap();
            let g = got.arrays.as_ref().unwrap();
            assert_eq!(g.get(&ArrayType::IntensityArray).unwrap().dtype, BinaryDataArrayType::Float32);
            assert_eq!(scan(i).arrays.as_ref().unwrap().intensities().unwrap().to_vec(), g.intensities().unwrap().to_vec(), "spectrum {i}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Replay an archive's spectra through the vendor writer with the encoding pre-scan on, as the
    /// native Waters lane runs it (zero runs kept, zstd 3, numpress requested): real data for the
    /// pre-scan where the Windows-only lane cannot run. The input must hold the reader's exact
    /// values (a `--no-numpress` build). Prints the `encoding_prescan` block and the sizes.
    /// `MZPC_PRESCAN_REPLAY=<in.mzpeak> MZPC_PRESCAN_OUT=<out.mzpeak> cargo test --release
    /// --bin mzpeak-convert encoding_prescan_replay -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn encoding_prescan_replay() {
        use super::{convert_vendor_reader_tallied, VendorHints};
        use mzpeak_prototyping::MzPeakReader;

        let input = std::path::PathBuf::from(std::env::var("MZPC_PRESCAN_REPLAY").expect("MZPC_PRESCAN_REPLAY"));
        let out = std::path::PathBuf::from(std::env::var("MZPC_PRESCAN_OUT").expect("MZPC_PRESCAN_OUT"));
        let mut r = MzPeakReader::new(&input).unwrap();
        let len = r.len();
        let hints = VendorHints { encoding_prescan: true, keep_zero_runs: true, ..VendorHints::default() };
        let numpress = Some(super::ChunkingStrategy::NumpressLinear { chunk_size: 50.0 });
        let started = std::time::Instant::now();
        convert_vendor_reader_tallied(&input, &out, numpress, 3, None, false, hints, len, |i| {
            r.get_spectrum(i).ok_or_else(|| anyhow::anyhow!("spectrum {i} unreadable"))
        })
        .unwrap();
        println!("{:#}", index_metadata(&out)["encoding_prescan"]);
        println!(
            "{len} spectra in {:.0} s: {} -> {} bytes",
            started.elapsed().as_secs_f64(),
            fs::metadata(&input).unwrap().len(),
            fs::metadata(&out).unwrap().len()
        );
    }

    /// The imzML lane (HUPO-PSI/mzPeak-specification#23): the file provenance mzdata consumes comes
    /// back into `file_description`, the pixel-size rule acts and declares what it did, "one way" is
    /// written as flyback, and a stated position z gets its column. Variants of one synthetic 3×3
    /// grid (100 µm pixels over 300 µm; `tests/fixtures/imaging`, from the mzML2mzPeak generator).
    #[test]
    fn imzml_imaging_metadata_is_checked_and_restored() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        let px = r#"<cvParam cvRef="IMS" accession="IMS:1000046" name="pixel size x" value="100.0" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/>"#;
        let py = r#"<cvParam cvRef="IMS" accession="IMS:1000047" name="pixel size y" value="100.0" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/>"#;
        assert!(base.contains(px) && base.contains(py));
        let dir = scratch("imzml-imaging");
        let convert_logged = |name: &str, imzml: String| -> (serde_json::Value, String) {
            std::fs::write(dir.join(format!("{name}.imzML")), imzml).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[dir.join(format!("{name}.imzML")).as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            (index_metadata(&out), err)
        };
        let convert = |name: &str, imzml: String| convert_logged(name, imzml).0;
        let param = |settings: &serde_json::Value, acc: &str| -> Option<serde_json::Value> {
            settings["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == acc).cloned()
        };
        let declared = |m: &serde_json::Value, entry: &str| -> bool {
            m["transformations"].to_string().contains(entry)
        };

        // As found: provenance restored, pixel sizes untouched, nothing declared.
        let m = convert("asis", base.clone());
        let contents: Vec<String> = m["file_description"]["contents"].as_array().unwrap().iter().map(|p| p["accession"].as_str().unwrap().to_string()).collect();
        for acc in ["IMS:1000031", "IMS:1000080", "IMS:1000091"] {
            assert!(contents.contains(&acc.to_string()), "{acc} missing from file_description: {contents:?}");
        }
        let sha = m["file_description"]["contents"].as_array().unwrap().iter().find(|p| p["accession"] == "IMS:1000091").unwrap();
        assert_eq!(sha["value"], "fd5c5dae18095ba7ab55a6ad1bd1175180b292a8");
        // The UUID as the header spells it, not mzdata's re-spelling of its parse.
        let uuid = m["file_description"]["contents"].as_array().unwrap().iter().find(|p| p["accession"] == "IMS:1000080").unwrap();
        assert_eq!(uuid["value"], "{1a2b3c4d-5e6f-7081-9203-b4c5d6e7f8a9}");
        let s = &m["scan_settings_list"][0];
        assert_eq!(param(s, "IMS:1000046").unwrap()["value"], 100.0);
        assert!(m.get("imaging_pixel_size").is_none(), "{:#}", m["imaging_pixel_size"]);
        // imzML is always marked imaging, without `--image`, with its grid and provenance.
        let img = &m["imaging"];
        assert_eq!((&img["is_imaging"], &img["coordinate_base"]), (&serde_json::json!(true), &serde_json::json!(1)), "{img:#}");
        assert_eq!(img["pixel_count"], serde_json::json!({"x": 3, "y": 3}));
        assert_eq!(img["pixel_count_source"], "declared");
        assert_eq!(img["pixel_size_um"], serde_json::json!({"x": 100.0, "y": 100.0}));
        assert_eq!(img["provenance"]["detected_from"], "imzML input");
        assert_eq!(img["provenance"]["pixel_size"], "as stated");
        assert!(img.get("images").is_none(), "no optical image was embedded");

        // x and y without a unit: micrometre, declared.
        let strip = |l: &str| l.replace(r#" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer""#, "");
        let m = convert("nounit", base.replace(px, &strip(px)).replace(py, &strip(py)));
        let s = &m["scan_settings_list"][0];
        assert_eq!(param(s, "IMS:1000046").unwrap()["unit"], "UO:0000017");
        assert!(declared(&m, super::imaging::UNIT_ASSUMED), "{:#}", m["transformations"]);
        assert_eq!(m["imaging_pixel_size"][0]["case"], "x and y without a unit: micrometre assumed");

        // One value that is an area (10000 µm²: √ × 3 = 300): its square root, declared.
        let area = r#"<cvParam cvRef="IMS" accession="IMS:1000046" name="pixel size" value="10000"/>"#;
        let m = convert("area", base.replace(px, area).replace(py, ""));
        let s = &m["scan_settings_list"][0];
        assert_eq!(param(s, "IMS:1000046").unwrap()["value"], 100.0);
        assert_eq!(param(s, "IMS:1000046").unwrap()["unit"], "UO:0000017");
        assert!(declared(&m, super::imaging::AREA_TO_LENGTH));
        // A lone IMS:1000046 also gives y (the vocabulary's definition): written as both, under the
        // vocabulary's names — "pixel size" named the area — and read as both by the marker, which
        // had no `pixel_size_um` for this archive through 0.16.0 (HUPO-PSI/mzPeak-specification#23).
        let both = |m: &serde_json::Value, value: serde_json::Value| {
            let s = &m["scan_settings_list"][0];
            for (acc, name) in [("IMS:1000046", "pixel size (x)"), ("IMS:1000047", "pixel size y")] {
                let p = param(s, acc).unwrap_or_else(|| panic!("no {acc}: {s:#}"));
                assert_eq!((&p["name"], &p["value"], &p["unit"]), (&serde_json::json!(name), &value, &serde_json::json!("UO:0000017")), "{acc}");
            }
            assert_eq!(m["imaging"]["pixel_size_um"], serde_json::json!({"x": 100.0, "y": 100.0}), "{:#}", m["imaging"]);
            assert_eq!(m["imaging"]["provenance"]["pixel_size"], "checked, see imaging_pixel_size");
            let written: Vec<&str> = m["imaging_pixel_size"][0]["written_um"].as_array().unwrap().iter().map(|r| r["accession"].as_str().unwrap()).collect();
            assert_eq!(written, ["IMS:1000046", "IMS:1000047"], "{:#}", m["imaging_pixel_size"]);
        };
        both(&m, serde_json::json!(100.0));
        // The same for a single length with its unit: nothing to declare, the value as stated.
        let length = r#"<cvParam cvRef="IMS" accession="IMS:1000046" name="pixel size" value="100" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/>"#;
        let m = convert("length", base.replace(px, length).replace(py, ""));
        both(&m, serde_json::json!(100));
        assert_eq!(m["imaging_pixel_size"][0]["case"], "one value: a length (value × count = extent)");
        assert!(!m["transformations"].to_string().contains("imzml:pixel-size"), "{:#}", m["transformations"]);

        // No pixel size at all: the marker says so (it said "as stated").
        let m = convert("unsized", base.replace(px, "").replace(py, ""));
        assert_eq!(m["imaging"]["provenance"]["pixel_size"], "none stated");
        assert!(m["imaging"].get("pixel_size_um").is_none() && m.get("imaging_pixel_size").is_none(), "{:#}", m["imaging"]);

        // x and y that do not multiply to the stated extent (2500 × 3 ≠ 300): written as stated,
        // with a warning and a row in the block.
        let (m, log) = convert_logged("offextent", base.replace(py, &py.replace("100.0", "2500")));
        let s = &m["scan_settings_list"][0];
        assert_eq!((&param(s, "IMS:1000046").unwrap()["value"], &param(s, "IMS:1000047").unwrap()["value"]), (&serde_json::json!(100.0), &serde_json::json!(2500)));
        let row = &m["imaging_pixel_size"][0];
        assert_eq!((&row["case"], &row["transformation"]), (&serde_json::json!("x and y with a unit"), &serde_json::Value::Null), "{row:#}");
        assert_eq!(row["extent_mismatches"], serde_json::json!(["IMS:1000047=2500 micrometer × 3 pixels is not the max dimension IMS:1000045=300 micrometer"]));
        assert_eq!(log.matches("is not the max dimension").count(), 1, "{log}");
        assert!(!m["transformations"].to_string().contains("imzml:pixel-size"), "{:#}", m["transformations"]);

        // The centimetre accession labelled micrometer: reported, not rewritten.
        let cm = |l: &str| l.replace("UO:0000017", "UO:0000015");
        let m = convert("cm", base.replace(px, &cm(px)).replace(py, &cm(py)));
        // mzdata takes the unit from the name when it knows the name, whatever the order: the archive
        // says which unit it wrote, and declares that it is not the stated accession.
        assert_eq!(m["imaging_pixel_size"][0]["unit_mismatches"].as_array().unwrap().len(), 2, "{:#}", m["imaging_pixel_size"]);
        let written = param(&m["scan_settings_list"][0], "IMS:1000046").unwrap()["unit"].clone();
        assert!(m["imaging_pixel_size"][0]["written_units"].to_string().contains(&format!("written {}", written.as_str().unwrap())), "{:#}", m["imaging_pixel_size"]);
        assert_eq!(declared(&m, super::imaging::UNIT_FROM_NAME), written != "UO:0000015");
        // The row's `written_um` units are the ones written, not the stated accession.
        let rows = m["imaging_pixel_size"][0]["written_um"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{:#}", m["imaging_pixel_size"]);
        for row in rows {
            let acc = row["accession"].as_str().unwrap();
            assert_eq!(row["unit"], param(&m["scan_settings_list"][0], acc).unwrap()["unit"], "{acc}: {:#}", m["imaging_pixel_size"]);
        }
        // A single value in that unit pair is read both ways against the extent (owner decision D4):
        // 100 "micrometer" × 3 = 300 µm passes by the name and is kept as it was; 0.01 passes only
        // as 0.01 cm (the accession) and is written as 100 µm, declared (it was dropped through
        // 0.17.0-rc.2; before review B17 it passed by accession and was written as 0.01 µm). A lone
        // x gives y too (the vocabulary's default), so the marker reads both and says `declared`;
        // a lone y says nothing about x: the marker has no `pixel_size_um` and says `unknown`, by
        // its own rule (the first cut of this unit asserted `declared` of the lone y).
        for (name, lone_x, value, by_accession) in [("cm_x", true, "100.0", false), ("cm_x_small", true, "0.01", true), ("cm_y", false, "100.0", false), ("cm_y_small", false, "0.01", true)] {
            let header = if lone_x { base.replace(py, "").replace(px, &cm(px).replace("100.0", value)) } else { base.replace(px, "").replace(py, &cm(py).replace("100.0", value)) };
            let m = convert(name, header);
            let s = &m["scan_settings_list"][0];
            assert!(!declared(&m, super::imaging::DROPPED), "{name}: {:#}", m["transformations"]);
            assert_eq!(declared(&m, super::imaging::UNIT_FROM_ACCESSION), by_accession, "{name}: {:#}", m["transformations"]);
            let written: Vec<&str> = if lone_x { vec!["IMS:1000046", "IMS:1000047"] } else { vec!["IMS:1000047"] };
            for acc in ["IMS:1000046", "IMS:1000047"] {
                match param(s, acc) {
                    Some(w) => assert!(written.contains(&acc) && (&w["value"], &w["unit"]) == (&serde_json::json!(100.0), &serde_json::json!("UO:0000017")), "{name}: {acc} {w:#}"),
                    None => assert!(!written.contains(&acc), "{name}: no {acc}: {s:#}"),
                }
            }
            if lone_x {
                assert_eq!((&m["imaging"]["pixel_size_um"], &m["imaging"]["pixel_size_source"]), (&serde_json::json!({"x": 100.0, "y": 100.0}), &serde_json::json!("declared")), "{name}: {:#}", m["imaging"]);
            } else {
                assert!(m["imaging"].get("pixel_size_um").is_none(), "{name}: {:#}", m["imaging"]);
                assert_eq!(m["imaging"]["pixel_size_source"], "unknown", "{name}: {:#}", m["imaging"]);
            }
        }

        // "one way" becomes flyback; a stated position z gets a column.
        let one_way = base
            .replace(px, &format!(r#"{px}<cvParam cvRef="IMS" accession="IMS:1000411" name="one way"/>"#))
            .replace(r#"name="position y" value="1"/>"#, r#"name="position y" value="1"/><cvParam cvRef="IMS" accession="IMS:1000052" name="position z" value="7"/>"#);
        let m = convert("oneway", one_way);
        let s = &m["scan_settings_list"][0];
        assert!(param(s, "IMS:1000411").is_none() && param(s, "IMS:1000413").is_some(), "{s:#}");
        assert!(declared(&m, super::imaging::ONE_WAY_AS_FLYBACK));
        let mut zip = zip::ZipArchive::new(std::fs::File::open(dir.join("oneway.mzpeak")).unwrap()).unwrap();
        let mut scans = Vec::new();
        zip.by_name("spectra_metadata_scans.parquet").unwrap().read_to_end(&mut scans).unwrap();
        let pf = parquet::file::reader::SerializedFileReader::new(bytes::Bytes::from(scans)).unwrap();
        let schema: Vec<String> = parquet::file::reader::FileReader::metadata(&pf).file_metadata().schema_descr().columns().iter().map(|c| c.path().string()).collect();
        // The imaging profile's column names (HUPO-PSI/mzPeak-specification#24), no `opt_` inflection.
        for c in ["position_x", "position_y", "position_z"] {
            assert!(schema.iter().any(|s| s == c), "no {c} column: {schema:?}");
        }
        assert!(!schema.iter().any(|c| c.contains("opt_IMS")), "{schema:?}");

        // Round trip through mzML: the positions come back as scan cvParams, and the mzML — no
        // longer imzML — is still detected as imaging by the positions it states.
        let mzml = dir.join("oneway.mzML");
        let (ok, _, err) = run_bin(&[dir.join("oneway.mzpeak").as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        assert!(std::fs::read_to_string(&mzml).unwrap().contains(r#"accession="IMS:1000050""#), "positions lost in the mzML export");
        let back = dir.join("back.mzpeak");
        let (ok, _, err) = run_bin(&[mzml.as_os_str(), "-o".as_ref(), back.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let m = index_metadata(&back);
        assert_eq!(m["imaging"]["is_imaging"], true, "{:#}", m["imaging"]);
        assert_eq!(m["imaging"]["provenance"]["detected_from"], "IMS:1000050/51 on the input's scans");
        assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 3, "y": 3}), "{:#}", m["imaging"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--pixel-size` (owner decision D3, 2026-10-01): written where the source settles no size,
    /// kept where it states the same, refused where it states another unless `--force`; declared
    /// and recorded on the imzML lane and on the rewrite of an archive; refused where there is no
    /// grid to size (a run that is not imaging, an mzML output) and when malformed; the config key
    /// in its three spellings.
    #[test]
    fn a_user_pixel_size_is_written_where_the_source_settles_none() {
        let dir = scratch("pixel-size-flag");
        let thyra = |name: &str| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/thyra")).join(format!("pixel_size_{name}.imzML"));
        let convert = |input: &std::path::Path, out: &str, extra: &[&str]| -> (bool, serde_json::Value, String) {
            let out = dir.join(out);
            let mut args: Vec<&std::ffi::OsStr> = vec![input.as_os_str(), "-o".as_ref(), out.as_os_str()];
            args.extend(extra.iter().map(std::ffi::OsStr::new));
            let (ok, _, err) = run_bin(&args, &[]);
            (ok, if ok { index_metadata(&out) } else { serde_json::Value::Null }, err)
        };
        let sizes = |m: &serde_json::Value| -> Vec<(String, f64, String)> {
            let mut v: Vec<(String, f64, String)> = m["scan_settings_list"][0]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| ["IMS:1000046", "IMS:1000047", "IMS:1000044", "IMS:1000045"].contains(&p["accession"].as_str().unwrap_or("")))
                .map(|p| (p["accession"].as_str().unwrap().into(), p["value"].as_f64().unwrap(), p["unit"].as_str().unwrap_or("").into()))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        let um = |acc: &str, v: f64| (acc.to_string(), v, "UO:0000017".to_string());
        let user_supplied = serde_json::json!(super::imaging::USER_SUPPLIED);
        // The unit contradiction without an extent: the rule drops the stated 50; --pixel-size 50
        // fills it (declared, recorded, the max dimension from the 3 × 2 counts).
        let (ok, m, err) = convert(&thyra("unit_contradiction"), "filled.mzpeak", &["--pixel-size", "50"]);
        assert!(ok, "{err}");
        assert_eq!((&m["imaging"]["pixel_size_um"], &m["imaging"]["pixel_size_source"]), (&serde_json::json!({"x": 50.0, "y": 50.0}), &serde_json::json!("user_supplied")), "{:#}", m["imaging"]);
        assert_eq!(m["imaging"]["provenance"]["pixel_size"], "user supplied (--pixel-size)");
        let declared = m["transformations"].as_array().unwrap();
        assert!(declared.contains(&user_supplied) && declared.contains(&serde_json::json!(super::imaging::DROPPED)), "the rule's drop stays declared beside the fill: {declared:?}");
        let rows = m["imaging_pixel_size"].as_array().unwrap();
        assert_eq!((rows.len(), rows[0]["case"].as_str(), rows[1]["case"].as_str()), (2, Some("one value, untestable"), Some("user supplied (--pixel-size)")), "{rows:#?}");
        assert_eq!(sizes(&m), [um("IMS:1000044", 150.0), um("IMS:1000045", 100.0), um("IMS:1000046", 50.0), um("IMS:1000047", 50.0)]);
        // The declared 50 µm: 50 agrees (nothing declared), 20 is refused naming both, --force
        // writes 20 × 25 over it and recomputes the stated max dimension.
        let (ok, m, err) = convert(&thyra("unit_declared"), "agrees.mzpeak", &["--pixel-size", "50"]);
        assert!(ok, "{err}");
        assert!(m["imaging"]["pixel_size_source"] == "declared" && m.get("imaging_pixel_size").is_none() && !m["transformations"].as_array().unwrap().contains(&user_supplied), "{m:#}");
        let (ok, _, err) = convert(&thyra("unit_declared"), "refused.mzpeak", &["--pixel-size", "20"]);
        assert!(!ok && err.contains("--pixel-size 20 µm") && err.contains("(IMS:1000046) = 50 µm") && err.contains("--force"), "{err}");
        assert!(!dir.join("refused.mzpeak").exists(), "nothing written");
        let (ok, m, err) = convert(&thyra("unit_declared"), "forced.mzpeak", &["--pixel-size", "20,25", "--force"]);
        assert!(ok, "{err}");
        assert_eq!((&m["imaging"]["pixel_size_um"], &m["imaging"]["pixel_size_source"]), (&serde_json::json!({"x": 20.0, "y": 25.0}), &serde_json::json!("user_supplied")));
        let row = &m["imaging_pixel_size"][0];
        assert_eq!((&row["overridden"], row["stated"].as_array().unwrap().len()), (&serde_json::json!(true), 2), "{row:#}");
        assert_eq!(sizes(&m), [um("IMS:1000044", 60.0), um("IMS:1000045", 50.0), um("IMS:1000046", 20.0), um("IMS:1000047", 25.0)]);
        // The rewrite lane: an archive without a size gains it, marker, declaration and row with it;
        // its mzML export then states the size; an archive with another size refuses it.
        let (ok, m, err) = convert(&thyra("unit_contradiction"), "unsized.mzpeak", &[]);
        assert!(ok && m["imaging"].get("pixel_size_um").is_none() && m["imaging"]["pixel_size_source"] == "unknown", "{err} {:#}", m["imaging"]);
        let (ok, m, err) = convert(&dir.join("unsized.mzpeak"), "rewritten.mzpeak", &["--pixel-size", "50"]);
        assert!(ok, "{err}");
        assert_eq!(
            (&m["imaging"]["pixel_size_um"], &m["imaging"]["pixel_size_source"], &m["imaging"]["provenance"]["pixel_size"]),
            (&serde_json::json!({"x": 50.0, "y": 50.0}), &serde_json::json!("user_supplied"), &serde_json::json!("user supplied (--pixel-size)")),
            "{:#}",
            m["imaging"]
        );
        assert!(m["transformations"].as_array().unwrap().contains(&user_supplied) && m["filter"].is_object(), "{m:#}");
        assert_eq!(m["imaging_pixel_size"].as_array().unwrap().len(), 2, "{:#}", m["imaging_pixel_size"]);
        assert_eq!(sizes(&m), [um("IMS:1000044", 150.0), um("IMS:1000045", 100.0), um("IMS:1000046", 50.0), um("IMS:1000047", 50.0)]);
        let mzml = dir.join("rewritten.mzML");
        let (ok, _, err) = run_bin(&[dir.join("rewritten.mzpeak").as_os_str(), "-o".as_ref(), mzml.as_os_str()], &[]);
        assert!(ok, "{err}");
        let text = std::fs::read_to_string(&mzml).unwrap();
        assert!(text.contains(r#"accession="IMS:1000046""#) && text.contains(r#"accession="IMS:1000047""#), "the export states the size");
        let (ok, _, err) = convert(&dir.join("forced.mzpeak"), "refused2.mzpeak", &["--pixel-size", "50"]);
        assert!(!ok && err.contains("the archive's scan settings states a pixel size that differs"), "{err}");
        // Refused where there is no grid: a run that is not imaging, an archive that is not, an mzML output.
        let (ok, _, err) = convert(std::path::Path::new(TINY), "tiny.mzpeak", &["--pixel-size", "10"]);
        assert!(!ok && err.contains("is not an imaging run"), "{err}");
        let (ok, _, err) = convert(std::path::Path::new(TINY), "tiny-plain.mzpeak", &[]);
        assert!(ok, "{err}");
        let (ok, _, err) = convert(&dir.join("tiny-plain.mzpeak"), "tiny-rewritten.mzpeak", &["--pixel-size", "10"]);
        assert!(!ok && err.contains("is not an imaging archive"), "{err}");
        let (ok, _, err) = convert(&thyra("unit_contradiction"), "out.mzML", &["--pixel-size", "10"]);
        assert!(!ok && err.contains("--pixel-size is not honoured"), "{err}");
        // Malformed sizes are refused before any lane opens the input (`=`: clap takes a bare `-5`
        // for a flag of its own and refuses it itself).
        for bad in ["0", "abc", "1,2,3", "-5", "inf"] {
            let flag = format!("--pixel-size={bad}");
            let (ok, _, err) = convert(&thyra("unit_contradiction"), "bad.mzpeak", &[&flag]);
            assert!(!ok && err.contains("--pixel-size") && !dir.join("bad.mzpeak").exists(), "{bad}: {err}");
        }
        // An axis stating no size but a count and a max dimension — the evidence D4 settles a size
        // by — tests the supplied size the other way round (this unit's first cut wrote 20 µm beside
        // a 150 µm × 3 px axis in silence): 50 fills and keeps the extents, 20 is refused naming the
        // extent before anything is written, --force writes 20 with the extents recomputed.
        let header = std::fs::read_to_string(thyra("unit_contradiction")).unwrap();
        let size_line = r#"<cvParam cvRef="IMS" accession="IMS:1000046" name="pixel size" value="50" unitCvRef="UO" unitAccession="UO:0000015" unitName="micrometer"/>"#;
        assert!(header.contains(size_line), "{header}");
        let extents = r#"<cvParam cvRef="IMS" accession="IMS:1000044" name="max dimension x" value="150" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/><cvParam cvRef="IMS" accession="IMS:1000045" name="max dimension y" value="100" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/>"#;
        std::fs::write(dir.join("extent_only.imzML"), header.replace(size_line, extents)).unwrap();
        std::fs::copy(thyra("unit_contradiction").with_extension("ibd"), dir.join("extent_only.ibd")).unwrap();
        let (ok, _, err) = convert(&dir.join("extent_only.imzML"), "extent-refused.mzpeak", &["--pixel-size", "20"]);
        assert!(!ok && err.contains("max dimension x (IMS:1000044) = 150 µm over 3 pixels, not 3 × 20 µm = 60 µm") && err.contains("--force"), "{err}");
        assert!(!dir.join("extent-refused.mzpeak").exists(), "nothing written");
        let (ok, m, err) = convert(&dir.join("extent_only.imzML"), "extent-filled.mzpeak", &["--pixel-size", "50"]);
        assert!(ok, "{err}");
        assert_eq!(sizes(&m), [um("IMS:1000044", 150.0), um("IMS:1000045", 100.0), um("IMS:1000046", 50.0), um("IMS:1000047", 50.0)]);
        assert_eq!((&m["imaging"]["pixel_size_source"], &m["imaging_pixel_size"][0]["max_dimension"]), (&serde_json::json!("user_supplied"), &serde_json::json!([])), "{:#}", m["imaging_pixel_size"]);
        let (ok, m, err) = convert(&dir.join("extent_only.imzML"), "extent-forced.mzpeak", &["--pixel-size", "20", "--force"]);
        assert!(ok, "{err}");
        assert_eq!(sizes(&m), [um("IMS:1000044", 60.0), um("IMS:1000045", 40.0), um("IMS:1000046", 20.0), um("IMS:1000047", 20.0)]);
        let row = &m["imaging_pixel_size"][0];
        assert_eq!((&row["overridden"], row["stated"].as_array().unwrap().len(), row["max_dimension"].as_array().unwrap().len()), (&serde_json::json!(true), 0, 2), "{row:#}");
        // The config key, in its three spellings; --force on the command line still folds in.
        for (yaml, want) in [("pixel_size: 50", (50.0, 50.0)), ("pixel_size: \"50,60\"", (50.0, 60.0)), ("pixel_size: [50, 60]", (50.0, 60.0))] {
            let cfg = dir.join("cfg.yaml");
            std::fs::write(&cfg, yaml).unwrap();
            let (ok, m, err) = convert(&thyra("unit_contradiction"), "cfg.mzpeak", &["-c", cfg.to_str().unwrap(), "--force"]);
            assert!(ok, "{yaml}: {err}");
            assert_eq!(m["imaging"]["pixel_size_um"], serde_json::json!({"x": want.0, "y": want.1}), "{yaml}");
        }
        // A config file's standing `force: true` overwrites outputs; it does not write over a stated
        // size — that acknowledgement is the command line's --force alone (it did, in silence).
        let cfg = dir.join("cfg-force.yaml");
        std::fs::write(&cfg, "pixel_size: 20\nforce: true\n").unwrap();
        let (ok, _, err) = convert(&thyra("unit_declared"), "cfg-force.mzpeak", &["-c", cfg.to_str().unwrap()]);
        assert!(!ok && err.contains("(IMS:1000046) = 50 µm") && err.contains("--force"), "{err}");
        let (ok, m, err) = convert(&thyra("unit_declared"), "cfg-force.mzpeak", &["-c", cfg.to_str().unwrap(), "--force"]);
        assert!(ok, "{err}");
        assert_eq!((&m["imaging"]["pixel_size_um"], &m["imaging_pixel_size"][0]["overridden"]), (&serde_json::json!({"x": 20.0, "y": 20.0}), &serde_json::json!(true)));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The `.ibd` is hashed against the checksum the imzML states (HUPO-PSI/mzPeak-specification#23:
    /// nothing checked it through 0.16.0, and the public chilli set states a SHA-1 its `.ibd` does not
    /// have). A match is recorded as verified; a mismatch keeps the stated value, warns once, is
    /// declared, and the marker holds the hash found; the conversion goes on either way. The `.ibd` is
    /// a source file with the SHA-1 it hashes to, whatever the header says.
    #[test]
    fn imzml_ibd_checksum_is_checked() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        const SHA1: &str = "fd5c5dae18095ba7ab55a6ad1bd1175180b292a8";
        let stated = format!(r#"<cvParam cvRef="IMS" accession="IMS:1000091" name="ibd SHA-1" value="{SHA1}"/>"#);
        assert!(base.contains(&stated));
        let dir = scratch("imzml-ibd-checksum");
        let convert = |name: &str, checksum: &str| -> (serde_json::Value, String) {
            std::fs::write(dir.join(format!("{name}.imzML")), base.replace(&stated, checksum)).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[dir.join(format!("{name}.imzML")).as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            (index_metadata(&out), err)
        };
        let content = |m: &serde_json::Value, acc: &str| m["file_description"]["contents"].as_array().unwrap().iter().find(|p| p["accession"] == acc).map(|p| p["value"].clone());
        let ibd_source = |m: &serde_json::Value, name: &str| {
            let files = m["file_description"]["source_files"].as_array().unwrap();
            assert_eq!(files[0]["name"], format!("{name}.imzML"), "the imzML stays first, the default: {files:#?}");
            assert_eq!(m["run"]["default_source_file_id"], files[0]["id"]);
            let sf = files.iter().find(|f| f["name"] == format!("{name}.ibd")).unwrap_or_else(|| panic!("no {name}.ibd in {files:#?}"));
            assert_eq!(sf["location"], "file://");
            let digest = sf["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == "MS:1000569").unwrap();
            assert_eq!(digest["value"], SHA1, "{name}: the SHA-1 the .ibd hashes to");
        };
        const MISMATCH: &str = super::imaging::IBD_CHECKSUM_MISMATCH;

        // As stated (upper case, as pyimzML writes it): verified, nothing declared.
        let (m, log) = convert("match", &stated.replace(SHA1, &SHA1.to_uppercase()));
        let p = &m["imaging"]["provenance"];
        assert_eq!((&p["ibd_checksum"], p.get("ibd_checksum_found")), (&serde_json::json!("verified"), None), "{p:#}");
        assert!(!m["transformations"].to_string().contains(MISMATCH) && !log.contains("does not match the checksum"), "{log}");
        ibd_source(&m, "match");

        // A SHA-1 the .ibd does not have: kept as stated, one warning, declared, the hash found.
        let wrong = "173bdf1701ab791b462fdfcbfd2f4ad6c5b26168";
        let (m, log) = convert("mismatch", &stated.replace(SHA1, wrong));
        assert_eq!(content(&m, "IMS:1000091"), Some(serde_json::json!(wrong)), "the stated value stays");
        let p = &m["imaging"]["provenance"];
        assert_eq!(p["ibd_checksum"], "mismatch", "{p:#}");
        assert_eq!(p["ibd_checksum_found"], serde_json::json!([{"accession": "IMS:1000091", "value": SHA1}]));
        assert!(m["transformations"].to_string().contains(MISMATCH), "{:#}", m["transformations"]);
        assert_eq!(log.matches("does not match the checksum").count(), 1, "{log}");
        assert!(log.contains(wrong) && log.contains(SHA1), "{log}");
        ibd_source(&m, "mismatch");

        // The other two algorithms the vocabulary has, hashed as stated.
        // The stated MD5 is decimal digits only: it stays the string the header states (it was
        // written as the number 123, through 0.16.0 too).
        const DIGITS: &str = "00000000000000000000000000000123";
        let md5 = format!(r#"<cvParam cvRef="IMS" accession="IMS:1000090" name="ibd MD5" value="{DIGITS}"/>"#);
        let (m, _) = convert("md5", &md5);
        assert_eq!(content(&m, "IMS:1000090"), Some(serde_json::json!(DIGITS)), "the stated value stays, a string");
        let p = &m["imaging"]["provenance"];
        assert_eq!(p["ibd_checksum"], "mismatch");
        let found = p["ibd_checksum_found"][0]["value"].as_str().unwrap().to_string();
        assert_eq!((p["ibd_checksum_found"][0]["accession"].as_str(), found.len()), (Some("IMS:1000090"), 32), "an MD5: {p:#}");
        let (m, _) = convert("md5_right", &md5.replace(DIGITS, &found));
        assert_eq!(m["imaging"]["provenance"]["ibd_checksum"], "verified");
        let sha256 = {
            use sha2::{Digest, Sha256};
            Sha256::digest(std::fs::read(ibd).unwrap()).iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        let (m, _) = convert("sha256", &format!(r#"<cvParam cvRef="IMS" accession="IMS:1000092" name="ibd SHA-256" value="{sha256}"/>"#));
        assert_eq!(m["imaging"]["provenance"]["ibd_checksum"], "verified");
        ibd_source(&m, "sha256");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 2 × 2 profile imzML written for the test in the binary mode `mode` (`continuous` or
    /// `processed`): one 12-point m/z axis (64-bit float, `100 + i`) and per spectrum 12 float32
    /// intensities with an all-zero stretch at each end and one inside (`[0,0,0, 5+k, 7, 0,0,0, 3,
    /// 0,0,0]`), so the writer's mask keeps indices 2..=9. In continuous mode every spectrum's m/z
    /// array is the one at offset 16, as the mode defines it; with `odd_axis` the last spectrum
    /// points at an array of its own (`axis + 0.5`), which the mode forbids. The `.ibd`'s SHA-1 and
    /// UUID are stated. Returns the path and the axis.
    fn profile_imzml(dir: &std::path::Path, name: &str, mode: &str, odd_axis: bool) -> (std::path::PathBuf, Vec<f64>) {
        use sha1::{Digest, Sha1};
        let template = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let head = &template[..template.find("<spectrumList").unwrap()];
        let centroid = r#"accession="MS:1000127" name="centroid spectrum""#;
        let processed = r#"<cvParam cvRef="IMS" accession="IMS:1000031" name="processed"/>"#;
        assert!(head.matches(centroid).count() == 2 && head.contains(processed) && head.contains("fd5c5dae18095ba7ab55a6ad1bd1175180b292a8"));
        let axis: Vec<f64> = (0..12).map(|i| 100.0 + i as f64).collect();
        let mut ibd: Vec<u8> = vec![0x1a, 0x2b, 0x3c, 0x4d, 0x5e, 0x6f, 0x70, 0x81, 0x92, 0x03, 0xb4, 0xc5, 0xd6, 0xe7, 0xf8, 0xa9];
        let shared_at = ibd.len();
        axis.iter().for_each(|v| ibd.extend(v.to_le_bytes()));
        let array = |group: &str, offset: usize, bytes: usize| {
            format!(
                r#"<binaryDataArray encodedLength="0"><referenceableParamGroupRef ref="{group}"/>
            <cvParam cvRef="IMS" accession="IMS:1000103" name="external array length" value="12"/>
            <cvParam cvRef="IMS" accession="IMS:1000102" name="external offset" value="{offset}"/>
            <cvParam cvRef="IMS" accession="IMS:1000104" name="external encoded length" value="{bytes}"/>
            <binary/></binaryDataArray>"#
            )
        };
        let mut spectra = String::new();
        for k in 0..4usize {
            let mz_at = if odd_axis && k == 3 {
                let at = ibd.len();
                axis.iter().for_each(|v| ibd.extend((v + 0.5).to_le_bytes()));
                at
            } else if mode == "continuous" {
                shared_at
            } else {
                let at = ibd.len();
                axis.iter().for_each(|v| ibd.extend(v.to_le_bytes()));
                at
            };
            let intensity_at = ibd.len();
            for v in [0.0f32, 0.0, 0.0, 5.0 + k as f32, 7.0, 0.0, 0.0, 0.0, 3.0, 0.0, 0.0, 0.0] {
                ibd.extend(v.to_le_bytes());
            }
            spectra.push_str(&format!(
                r#"<spectrum id="Scan={}" defaultArrayLength="0" index="{k}">
        <referenceableParamGroupRef ref="spectrum1"/>
        <scanList count="1"><cvParam cvRef="MS" accession="MS:1000795" name="no combination"/>
          <scan>{}</scan></scanList>
        <binaryDataArrayList count="2">{}{}</binaryDataArrayList></spectrum>
"#,
                k + 1,
                position(k % 2 + 1, k / 2 + 1),
                array("mzArray", mz_at, 96),
                array("intensityArray", intensity_at, 48),
            ));
        }
        let sha1: String = Sha1::digest(&ibd).iter().map(|b| format!("{b:02x}")).collect();
        let text = format!(
            "{}<spectrumList count=\"4\" defaultDataProcessingRef=\"dp1\">\n{spectra}</spectrumList></run></mzML>\n",
            head.replace(centroid, r#"accession="MS:1000128" name="profile spectrum""#)
                .replace(processed, &format!(r#"<cvParam cvRef="IMS" accession="IMS:10000{}" name="{mode}"/>"#, if mode == "continuous" { "30" } else { "31" }))
                .replace("fd5c5dae18095ba7ab55a6ad1bd1175180b292a8", &sha1)
        );
        std::fs::write(dir.join(format!("{name}.ibd")), ibd).unwrap();
        let path = dir.join(format!("{name}.imzML"));
        std::fs::write(&path, text).unwrap();
        (path, axis)
    }

    /// The m/z arrays of the first `n` spectra of an archive, as the reader decodes them.
    fn stored_mz(archive: &std::path::Path, n: usize) -> Vec<Vec<f64>> {
        use mzpeak_prototyping::MzPeakReader;
        let mut r = MzPeakReader::new(archive).unwrap();
        (0..n).map(|i| r.get_spectrum(i).unwrap().arrays.as_ref().unwrap().mzs().unwrap().to_vec()).collect()
    }

    /// Owner decision D2 (2026-10-01): a continuous-mode imzML (`IMS:1000030`) is written with the
    /// zero runs kept without being asked, so every pixel decodes to the one m/z axis the file
    /// stores — masked, each pixel kept a different subset of it and one source m/z decoded to
    /// several values across pixels (171.33333 → 8 values in the 9 pixels of `Example_Continuous`,
    /// HUPO-PSI/mzPeak-specification#23) — nothing lossy is declared that did not happen, and the
    /// marker states the mode and whether every spectrum did hold the same array. A processed-mode
    /// file is masked as before, `--keep-zero-runs` its override. Decision D10 beside it: the
    /// marker's `mz_range` is the STORED arrays' range, which the mask narrows on such a file.
    #[test]
    fn imzml_continuous_mode_keeps_zero_runs_and_states_the_shared_axis() {
        let dir = scratch("imzml-continuous");
        let convert = |name: &str, src: &std::path::Path, flags: &[&str]| -> (std::path::PathBuf, serde_json::Value, String) {
            let out = dir.join(format!("{name}.mzpeak"));
            let mut args: Vec<&std::ffi::OsStr> = vec![src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
            args.extend(flags.iter().map(|f| std::ffi::OsStr::new(f)));
            let (ok, _, err) = run_bin(&args, &[]);
            assert!(ok, "{name}: {err}");
            let m = index_metadata(&out);
            (out, m, err)
        };
        let masked = |m: &serde_json::Value| m["transformations"].to_string().contains("zero-run-mask");
        let points = |m: &serde_json::Value| (m["fidelity"]["spectra_data"]["source_points"].as_u64(), m["fidelity"]["spectra_data"]["stored_points"].as_u64());

        // Continuous: kept, said so, the mode and the verified shared axis in the marker, and the
        // four pixels decode to one axis — the source's, exactly: the axis is 32-bit values, so the
        // default m/z encoding is delta (P2, the sample-based rule), and nothing lossy is declared.
        let (src, axis) = profile_imzml(&dir, "cont", "continuous", false);
        let (out, m, log) = convert("cont", &src, &[]);
        assert!(!masked(&m), "{:#}", m["transformations"]);
        assert!(log.contains("continuous-mode imzML (IMS:1000030): zero runs kept"), "{log}");
        assert_eq!((m["imaging"]["storage_mode"].as_str(), m["imaging"]["shared_mz_axis"].as_bool()), (Some("continuous"), Some(true)), "{:#}", m["imaging"]);
        assert_eq!(points(&m), (Some(48), Some(48)), "{:#}", m["fidelity"]);
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 100.0, "max": 111.0}));
        let decoded = stored_mz(&out, 4);
        assert!(decoded.iter().all(|d| d == &decoded[0]), "one axis for every pixel: {decoded:?}");
        assert_eq!(decoded[0].len(), 12);
        assert_eq!(decoded[0], axis, "the one axis, exactly");
        let applied = m["transformations"].to_string();
        assert!(!applied.contains("numpress-linear") && !applied.contains("delta-ulp"), "an exact encoding, nothing lossy declared: {:#}", m["transformations"]);
        assert_eq!(m["fidelity"]["mz_error"], serde_json::json!([]), "{:#}", m["fidelity"]);
        assert_eq!(m["encoding_prescan"]["chosen"]["mz"], "delta", "{:#}", m["encoding_prescan"]);

        // Continuous by its header, but one spectrum holds another array: kept all the same (the
        // header's claim decided the mask), `shared_mz_axis` false, one warning with the count.
        let (src, _) = profile_imzml(&dir, "odd", "continuous", true);
        let (_, m, log) = convert("odd", &src, &[]);
        assert!(!masked(&m));
        assert_eq!(m["imaging"]["shared_mz_axis"], false, "{:#}", m["imaging"]);
        assert!(log.contains("1 of 4 differ from the first; metadata.imaging.shared_mz_axis is false"), "{log}");
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 100.0, "max": 111.5}));

        // Processed: masked as before, the mode stated, no shared-axis claim; the stored range is
        // what the mask left (the edge runs go, index 2 to 9); `--keep-zero-runs` is the override.
        let (src, _) = profile_imzml(&dir, "proc", "processed", false);
        let (_, m, log) = convert("proc", &src, &[]);
        assert!(masked(&m), "{:#}", m["transformations"]);
        assert!(!log.contains("zero runs kept"), "{log}");
        assert_eq!(m["imaging"]["storage_mode"], "processed");
        assert!(m["imaging"].get("shared_mz_axis").is_none(), "{:#}", m["imaging"]);
        assert_eq!(points(&m), (Some(48), Some(28)), "7 of 12 points per spectrum: {:#}", m["fidelity"]);
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 102.0, "max": 109.0}), "{:#}", m["imaging"]);
        let (_, m, _) = convert("proc_keep", &src, &["--keep-zero-runs"]);
        assert!(!masked(&m));
        assert_eq!(points(&m), (Some(48), Some(48)));
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 100.0, "max": 111.0}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `ms_level` column of an archive's `spectra_metadata.parquet`, in row order (the member is
    /// extracted into `dir`).
    fn stored_ms_levels(archive: &std::path::Path, dir: &std::path::Path) -> Vec<i64> {
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let meta = extract_zip_entry(&mut zip, "spectra_metadata.parquet", dir);
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&meta).unwrap()).unwrap().build().unwrap();
        let mut levels = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let level = arrow::compute::cast(batch.column_by_name("ms_level").unwrap(), &arrow::datatypes::DataType::Int64).unwrap();
            levels.extend(level.as_any().downcast_ref::<arrow::array::Int64Array>().unwrap().iter().map(|v| v.unwrap()));
        }
        levels
    }

    /// Owner decision D6 (2026-10-01): a spectrum typed `MS1 spectrum` (MS:1000579) that states
    /// `ms level` 0 — the ms-imaging.org example files, the DESI set and the GBM set all do, in
    /// their shared `spectrum1` group — is written with `ms_level` 1, declared, warned once with the
    /// count; the direct mzML export writes level 1 too, with the warning as its declaration. A
    /// file stating level 1 declares nothing.
    #[test]
    fn imzml_ms_level_zero_on_ms1_spectra_is_written_as_one() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        let one = r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="1"/>"#;
        assert!(base.contains(one));
        let dir = scratch("imzml-ms-level-0");
        let levels = |archive: &std::path::Path| stored_ms_levels(archive, &dir);
        for (name, level, raised) in [("zero", r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="0"/>"#, true), ("one", one, false)] {
            std::fs::write(dir.join(format!("{name}.imzML")), base.replace(one, level)).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            let src = dir.join(format!("{name}.imzML"));
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            let m = index_metadata(&out);
            assert_eq!(m["transformations"].to_string().contains(super::imaging::MS_LEVEL_0_AS_1), raised, "{name}: {:#}", m["transformations"]);
            assert_eq!(err.matches("state ms level 0; written with ms_level 1").count(), usize::from(raised), "{name}: {err}");
            if raised {
                assert!(err.contains("9 spectra typed MS1 spectrum (MS:1000579) state ms level 0"), "{err}");
            }
            assert_eq!(levels(&out), vec![1; 9], "{name}");
            // The direct export: level 1 in the text, the warning its declaration.
            let mzml = dir.join(format!("{name}.mzML"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            let text = std::fs::read_to_string(&mzml).unwrap();
            assert_eq!(text.matches(r#"name="ms level" value="1""#).count(), 9, "{name}");
            assert!(!text.contains(r#"name="ms level" value="0""#), "{name}");
            assert_eq!(err.contains("state ms level 0; written with ms level 1"), raised, "{name}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 0.17.1: `metadata.imaging.mz_range` is over the MS1 spectra — `ms_level` 1 as the archive
    /// holds it — as the imaging profile defines the key (HUPO-PSI/mzPeak-specification#25); 0.17.0
    /// took every spectrum of the run. Two MS2 pixels holding the run's smallest and largest m/z do
    /// not widen it, on the imzML lane and on the lane of an mzML stating positions; a run of MS2
    /// spectra alone is an imaging archive all the same and has no `mz_range`.
    #[test]
    fn the_imaging_mz_range_is_over_the_ms1_spectra() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        let ms1 = [r#"<cvParam cvRef="MS" accession="MS:1000579" name="MS1 spectrum"/>"#, r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="1"/>"#];
        let ms2 = [r#"<cvParam cvRef="MS" accession="MS:1000580" name="MSn spectrum"/>"#, r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>"#];
        let group = r#"<referenceableParamGroup id="spectrum1">"#;
        assert!(base.matches(ms1[0]).count() == 2 && base.matches(ms1[1]).count() == 1 && base.contains(group));
        let dir = scratch("imzml-mz-range-ms1");
        let convert = |name: &str, src: &std::path::Path| -> serde_json::Value {
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            index_metadata(&out)
        };
        let imzml = |name: &str, text: String| -> std::path::PathBuf {
            std::fs::write(dir.join(format!("{name}.imzML")), text).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            dir.join(format!("{name}.imzML"))
        };

        // As the fixture is, nine MS1 pixels: the whole run, 201.1 (pixel 1) to 208.3 (pixel 9).
        let m = convert("ms1", &imzml("ms1", base.clone()));
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.1, "max": 208.3}), "{:#}", m["imaging"]);

        // Pixels 1 and 9 as MS2 spectra (a second param group): the range is the seven MS1 pixels',
        // 201.2 (pixel 4) to 206.8 (pixels 6 and 8). 0.17.0 wrote [201.1, 208.3].
        let mut spectra: Vec<String> = base.split("<spectrum ").map(str::to_string).collect();
        assert_eq!(spectra.len(), 10);
        for k in [1, 9] {
            spectra[k] = spectra[k].replacen(r#"ref="spectrum1""#, r#"ref="spectrum2""#, 1);
        }
        let ms2_group = format!(r#"<referenceableParamGroup id="spectrum2">{}{}<cvParam cvRef="MS" accession="MS:1000127" name="centroid spectrum"/></referenceableParamGroup>"#, ms2[0], ms2[1]);
        let mixed = spectra.join("<spectrum ").replace(group, &format!("{ms2_group}\n    {group}")).replace(r#"<referenceableParamGroupList count="3">"#, r#"<referenceableParamGroupList count="4">"#);
        let m = convert("mixed", &imzml("mixed", mixed));
        assert_eq!(stored_ms_levels(&dir.join("mixed.mzpeak"), &dir), vec![2, 1, 1, 1, 1, 1, 1, 1, 2]);
        assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 3, "y": 3}), "the MS2 pixels are pixels: {:#}", m["imaging"]);
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.2, "max": 206.8}), "{:#}", m["imaging"]);

        // The same run as an mzML stating positions (the archive's own export): the other lane.
        let mzml = dir.join("mixed.mzML");
        let (ok, _, err) = run_bin(&[dir.join("mixed.mzpeak").as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let m = convert("mixed_mzml", &mzml);
        assert_eq!(m["imaging"]["provenance"]["detected_from"], "IMS:1000050/51 on the input's scans");
        assert_eq!(stored_ms_levels(&dir.join("mixed_mzml.mzpeak"), &dir), vec![2, 1, 1, 1, 1, 1, 1, 1, 2]);
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.2, "max": 206.8}), "{:#}", m["imaging"]);

        // Every pixel an MS2 spectrum: an imaging archive with its grid, and no `mz_range` (the
        // profile: "absent when there are none"). 0.17.0 wrote [201.1, 208.3].
        let m = convert("ms2", &imzml("ms2", base.replace(ms1[0], ms2[0]).replace(ms1[1], ms2[1])));
        assert_eq!(stored_ms_levels(&dir.join("ms2.mzpeak"), &dir), vec![2; 9]);
        assert_eq!((&m["imaging"]["is_imaging"], &m["imaging"]["pixel_count"]), (&serde_json::json!(true), &serde_json::json!({"x": 3, "y": 3})), "{:#}", m["imaging"]);
        assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "MS1" is the level the archive holds, not the one the source states: the Thyra fixtures type
    /// their spectra `MS1 spectrum` at `ms level` 0, the converter writes them at level 1 (owner
    /// decision D6), and they are the spectra `mz_range` is over. The range is observed after that
    /// rule; taken by the stated level, these files — and the ms-imaging.org examples, the DESI set
    /// and the GBM set of the corpus — would have lost the key.
    #[test]
    fn imzml_ms_level_zero_spectra_are_the_ms1_spectra_of_the_mz_range() {
        let dir = scratch("imzml-mz-range-level-0");
        for name in ["unit_declared", "area_old_name"] {
            let src = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/thyra")).join(format!("pixel_size_{name}.imzML"));
            assert!(std::fs::read_to_string(&src).unwrap().contains(r#"name="ms level" value="0""#), "{name}");
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            let m = index_metadata(&out);
            assert!(m["transformations"].to_string().contains(super::imaging::MS_LEVEL_0_AS_1), "{name}: {:#}", m["transformations"]);
            assert_eq!(stored_ms_levels(&out, &dir), vec![1; 6], "{name}");
            // The one axis of the six pixels (continuous mode, zero runs kept): the 60 doubles after
            // the `.ibd`'s UUID, 183.8 to 184.39 (to the last bit, 184.38999999999947).
            let ibd = std::fs::read(src.with_extension("ibd")).unwrap();
            let axis = |i: usize| f64::from_le_bytes(ibd[16 + 8 * i..24 + 8 * i].try_into().unwrap());
            assert_eq!((axis(0), (axis(59) * 100.0).round()), (183.8, 18439.0), "{name}");
            assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": axis(0), "max": axis(59)}), "{name}: {:#}", m["imaging"]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `mz_range` is over the *positioned* MS1 spectra: a spectrum written without a position is no
    /// pixel. Pixel 1 of the fixture holds the run's smallest m/z (201.1); at `position x` 0 its
    /// position is removed, the spectrum stays (at `ms_level` 1), and the range is the eight
    /// pixels' — on the imzML lane and on the lane of an mzML stating positions, where that
    /// spectrum states none. Where it is the run's one MS1 spectrum the key is absent, and the log
    /// says so. The log also says so of an mzML whose MS1 spectra state `ms level` 0: the rule that
    /// writes those at level 1 is the imzML lane's, the archive holds them at level 0, and with no
    /// line the key was dropped in silence (0.17.0 wrote it).
    #[test]
    fn the_imaging_mz_range_is_over_the_positioned_spectra() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        let dir = scratch("imzml-mz-range-positioned");
        let convert = |name: &str, src: &std::path::Path| -> (serde_json::Value, String) {
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            (index_metadata(&out), err)
        };
        let imzml = |name: &str, text: &str| -> std::path::PathBuf {
            std::fs::write(dir.join(format!("{name}.imzML")), text).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            dir.join(format!("{name}.imzML"))
        };
        let export = |name: &str| -> std::path::PathBuf {
            let mzml = dir.join(format!("{name}.mzML"));
            let (ok, _, err) = run_bin(&[dir.join(format!("{name}.mzpeak")).as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            mzml
        };
        const NOT_WRITTEN: &str = "no positioned spectrum written at ms_level 1 holds an m/z; metadata.imaging.mz_range is not written";

        // Pixel 1 (the first spectrum, the run's 201.1) at x = 0. 0.17.0 wrote [201.1, 208.3].
        let x1 = r#"<cvParam cvRef="IMS" accession="IMS:1000050" name="position x" value="1"/>"#;
        let x0 = x1.replace(r#"value="1""#, r#"value="0""#);
        assert!(base.find(x1).is_some_and(|at| base[..at].matches("<spectrum ").count() == 1));
        let off_grid = base.replacen(x1, &x0, 1);
        let (m, log) = convert("off_grid", &imzml("off_grid", &off_grid));
        assert!(log.contains("a scan position is not a pixel index"), "{log}");
        assert_eq!(stored_ms_levels(&dir.join("off_grid.mzpeak"), &dir), vec![1; 9]);
        let rows = scan_positions(&dir.join("off_grid.mzpeak")).unwrap();
        assert_eq!((rows[0], rows.iter().filter(|r| r.0.is_some() && r.1.is_some()).count()), ((None, None), 8), "{rows:?}");
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.2, "max": 208.3}), "{:#}", m["imaging"]);
        assert!(!log.contains(NOT_WRITTEN), "{log}");

        // Pixel 1 with a valid x and y and `position z` 0: z is removed, the pixel stays and counts.
        let z0 = r#"<cvParam cvRef="IMS" accession="IMS:1000052" name="position z" value="0"/>"#;
        let (m, log) = convert("bad_z", &imzml("bad_z", &base.replacen(x1, &format!("{x1}{z0}"), 1)));
        assert!(log.contains("position z is not a pixel index"), "{log}");
        assert_eq!(scan_positions(&dir.join("bad_z.mzpeak")).unwrap().iter().filter(|r| r.0.is_some() && r.1.is_some()).count(), 9);
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.1, "max": 208.3}), "{:#}", m["imaging"]);

        // The archive's own export: an mzML whose first spectrum states no position.
        let mzml = export("off_grid");
        let (m, _) = convert("off_grid_mzml", &mzml);
        assert_eq!(m["imaging"]["provenance"]["detected_from"], "IMS:1000050/51 on the input's scans");
        assert_eq!(scan_positions(&dir.join("off_grid_mzml.mzpeak")).unwrap()[0], (None, None));
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.2, "max": 208.3}), "{:#}", m["imaging"]);

        // The eight pixels as MS2 spectra (a second param group): the run's one MS1 spectrum has no
        // position, so there is no MS1 pixel and no `mz_range`.
        let group = r#"<referenceableParamGroup id="spectrum1">"#;
        let ms2_group = concat!(
            r#"<referenceableParamGroup id="spectrum2"><cvParam cvRef="MS" accession="MS:1000580" name="MSn spectrum"/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000511" name="ms level" value="2"/>"#,
            r#"<cvParam cvRef="MS" accession="MS:1000127" name="centroid spectrum"/></referenceableParamGroup>"#
        );
        let mut spectra: Vec<String> = off_grid.split("<spectrum ").map(str::to_string).collect();
        assert_eq!(spectra.len(), 10);
        for s in &mut spectra[2..] {
            *s = s.replacen(r#"ref="spectrum1""#, r#"ref="spectrum2""#, 1);
        }
        let lone = spectra.join("<spectrum ").replace(group, &format!("{ms2_group}\n    {group}")).replace(r#"<referenceableParamGroupList count="3">"#, r#"<referenceableParamGroupList count="4">"#);
        let (m, log) = convert("lone", &imzml("lone", &lone));
        assert_eq!(stored_ms_levels(&dir.join("lone.mzpeak"), &dir), vec![1, 2, 2, 2, 2, 2, 2, 2, 2]);
        assert_eq!(m["imaging"]["is_imaging"], true, "{:#}", m["imaging"]);
        assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);
        assert!(log.contains(&format!("{NOT_WRITTEN} (0 positioned spectra are written at ms_level 0")), "{log}");

        // The fixture as an mzML stating positions, its nine MS1 spectra at `ms level` 0: the archive
        // holds them at level 0 (no level rule on this lane), the key is absent, and the log says why.
        let (m, _) = convert("ms1", &imzml("ms1", &base));
        assert_eq!(m["imaging"]["mz_range"], serde_json::json!({"min": 201.1, "max": 208.3}), "{:#}", m["imaging"]);
        let text = std::fs::read_to_string(export("ms1")).unwrap();
        let (one, zero) = (r#"name="ms level" value="1""#, r#"name="ms level" value="0""#);
        assert_eq!(text.matches(one).count(), 9);
        let level_0 = dir.join("level_0.mzML");
        std::fs::write(&level_0, text.replace(one, zero)).unwrap();
        let (m, log) = convert("level_0", &level_0);
        assert_eq!(stored_ms_levels(&dir.join("level_0.mzpeak"), &dir), vec![0; 9]);
        assert_eq!(m["imaging"]["is_imaging"], true, "{:#}", m["imaging"]);
        assert!(m["imaging"].get("mz_range").is_none(), "{:#}", m["imaging"]);
        assert!(log.contains(&format!("{NOT_WRITTEN} (9 positioned spectra are written at ms_level 0")), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `metadata.imaging.mz_range` of a converted imzML against the imaging profile's schema for the
    /// key (HUPO-PSI/mzPeak-specification#25, `schema/mzpeak_index.json`, the fragment below): an
    /// object, `min` and `max` both required, both numbers. 0.17.0 wrote the array `[min, max]`,
    /// which that schema rejected on all eight imaging archives of the example corpus. The fragment
    /// is checked by hand (no JSON-schema crate): type, required, the type of each property.
    #[test]
    fn the_imaging_mz_range_validates_against_the_profile_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "description": "The m/z range over the MS1 spectra; absent when there are none.",
            "required": ["min", "max"],
            "properties": {"min": {"type": "number"}, "max": {"type": "number"}}
        });
        let dir = scratch("imzml-mz-range-schema");
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging");
        for (name, src) in [("declared_grid", format!("{fixtures}/Synthetic_DeclaredGrid.imzML")), ("thyra", format!("{fixtures}/thyra/pixel_size_unit_declared.imzML"))] {
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_ref(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            let m = index_metadata(&out);
            let range = &m["imaging"]["mz_range"];
            assert_eq!(schema["type"], "object");
            let object = range.as_object().unwrap_or_else(|| panic!("{name}: mz_range is not an object: {range:#}"));
            for key in schema["required"].as_array().unwrap() {
                assert!(object.contains_key(key.as_str().unwrap()), "{name}: mz_range lacks the required {key}: {range:#}");
            }
            for (key, property) in schema["properties"].as_object().unwrap() {
                assert_eq!(property["type"], "number");
                assert!(object.get(key).is_none_or(|v| v.is_number()), "{name}: mz_range.{key} is not a number: {range:#}");
            }
            assert!(range["min"].as_f64() <= range["max"].as_f64(), "{name}: {range:#}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Owner decision D7 (2026-10-01): an `.ibd` that begins with another UUID than the imzML states
    /// is not the pair the imzML describes — the signal could be another run's — and is refused,
    /// before anything is written, with both UUIDs in the message; `--force` converts it anyway,
    /// warned, declared and recorded as rc.2 did. A checksum mismatch alone goes on converting
    /// (a damaged copy of the right data). Both lanes: the archive and the direct mzML export. An
    /// `.ibd` shorter than a UUID is refused the same way, the message giving its length.
    #[test]
    fn imzml_ibd_uuid_mismatch_refuses_unless_forced() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        const STATED: &str = "{1a2b3c4d-5e6f-7081-9203-b4c5d6e7f8a9}";
        const OTHER: &str = "{2487DB05-6594-49DA-8B16-D4C1FA24CA57}";
        const SHA1: &str = "fd5c5dae18095ba7ab55a6ad1bd1175180b292a8";
        assert!(base.contains(STATED) && base.contains(SHA1));
        let dir = scratch("imzml-ibd-uuid");
        std::fs::write(dir.join("bad.imzML"), base.replace(STATED, OTHER)).unwrap();
        std::fs::copy(ibd, dir.join("bad.ibd")).unwrap();
        std::fs::write(dir.join("sum.imzML"), base.replace(SHA1, "173bdf1701ab791b462fdfcbfd2f4ad6c5b26168")).unwrap();
        std::fs::copy(ibd, dir.join("sum.ibd")).unwrap();
        let src = dir.join("bad.imzML");
        for ext in ["mzpeak", "mzML"] {
            let out = dir.join(format!("bad.{ext}"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str()], &[]);
            assert!(!ok, "{ext}: refused: {err}");
            assert!(err.contains("the .ibd begins with UUID 1a2b3c4d5e6f70819203b4c5d6e7f8a9, the imzML states {2487DB05-6594-49DA-8B16-D4C1FA24CA57}"), "{ext}: {err}");
            assert!(err.contains("Not converted. Pass --force"), "{ext}: {err}");
            assert!(!out.exists(), "{ext}: nothing written");
            assert!(fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp")), "{ext}: no temp left");
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{ext}: forced: {err}");
            assert!(err.contains("they are not the pair the imzML describes") && err.contains("--force"), "{ext}: {err}");
            assert!(out.exists());
        }
        let m = index_metadata(&dir.join("bad.mzpeak"));
        let p = &m["imaging"]["provenance"];
        assert_eq!((p["ibd_uuid"].as_str(), p["ibd_uuid_found"].as_str()), (Some("mismatch"), Some("1a2b3c4d5e6f70819203b4c5d6e7f8a9")), "{p:#}");
        assert!(m["transformations"].to_string().contains(super::imaging::IBD_UUID_MISMATCH), "{:#}", m["transformations"]);
        let uuid = m["file_description"]["contents"].as_array().unwrap().iter().find(|p| p["accession"] == "IMS:1000080").unwrap();
        assert_eq!(uuid["value"], OTHER, "the stated value stays");
        // A checksum mismatch alone: converted, declared, no --force needed.
        let out = dir.join("sum.mzpeak");
        let (ok, _, err) = run_bin(&[dir.join("sum.imzML").as_os_str(), "-o".as_ref(), out.as_os_str()], &[]);
        assert!(ok, "{err}");
        let m = index_metadata(&out);
        assert_eq!((m["imaging"]["provenance"]["ibd_checksum"].as_str(), m["imaging"]["provenance"]["ibd_uuid"].as_str()), (Some("mismatch"), Some("verified")));
        // An `.ibd` shorter than a UUID (empty, truncated) begins with no UUID: refused, the message
        // giving the length instead of an empty UUID.
        for (name, bytes) in [("empty", 0usize), ("short", 5)] {
            let src = dir.join(format!("{name}.imzML"));
            std::fs::write(&src, &base).unwrap();
            std::fs::write(dir.join(format!("{name}.ibd")), vec![0u8; bytes]).unwrap();
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str()], &[]);
            assert!(!ok, "{name}: refused: {err}");
            assert!(err.contains(&format!("the .ibd begins with no UUID (the .ibd is {bytes} bytes long), the imzML states {STATED}")), "{name}: {err}");
            assert!(!out.exists(), "{name}: nothing written");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Owner decision D11 (2026-10-01): the header's `<contact>` is dropped by default, with a note,
    /// and carried under `--keep-contact` (config `keep_contact` too) into the archive's
    /// `file_description.contacts` — the spec's slot: `contact_name`, `contact_affiliation`, every
    /// param — and into both mzML exports, as `<contact>` after the source files. The export of an
    /// archive writes what the archive holds, flag or not. The test header is Latin-1, as the
    /// ms-imaging.org example files are (Thorsten Schramm's affiliation has an umlaut).
    #[test]
    fn keep_contact_carries_the_contact_into_the_archive_and_both_exports() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        const AFFILIATION: &str = "Institut f\u{fc}r Anorganische und Analytische Chemie";
        let contact = format!(
            r#"    <contact>
      <cvParam cvRef="MS" accession="MS:1000586" name="contact name" value="Thorsten Schramm"/>
      <cvParam cvRef="MS" accession="MS:1000590" name="contact organization" value="{AFFILIATION}"/>
      <cvParam cvRef="MS" accession="MS:1000587" name="contact address" value="Schubertstraße 60, Gießen, Germany"/>
      <cvParam cvRef="MS" accession="MS:1000588" name="contact URL" value="https://example.org/~schramm"/>
      <cvParam cvRef="MS" accession="MS:1000589" name="contact email" value="thorsten.schramm@example.org"/>
    </contact>
  </fileDescription>"#
        );
        assert!(base.contains("  </fileDescription>") && base.contains(r#"encoding="ISO-8859-1""#));
        let dir = scratch("keep-contact");
        // Written as the Latin-1 bytes the declaration promises.
        let latin1: Vec<u8> = base.replace("  </fileDescription>", &contact).chars().map(|c| u8::try_from(u32::from(c)).expect("Latin-1")).collect();
        std::fs::write(dir.join("c.imzML"), latin1).unwrap();
        std::fs::copy(ibd, dir.join("c.ibd")).unwrap();
        let src = dir.join("c.imzML");
        let run = |out: &std::path::Path, flags: &[&str], envs: &[(&str, &str)]| -> String {
            let mut args: Vec<&std::ffi::OsStr> = vec![src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()];
            args.extend(flags.iter().map(|f| std::ffi::OsStr::new(f)));
            let (ok, _, err) = run_bin(&args, envs);
            assert!(ok, "{}: {err}", out.display());
            err
        };
        let accessions = |c: &serde_json::Value| -> Vec<String> { c["parameters"].as_array().unwrap().iter().map(|p| p["accession"].as_str().unwrap().to_string()).collect() };

        // Default: dropped, one note naming the contact.
        let plain = dir.join("plain.mzpeak");
        let log = run(&plain, &[], &[]);
        let m = index_metadata(&plain);
        assert!(m["file_description"].get("contacts").is_none(), "{:#}", m["file_description"]);
        assert!(log.contains("the header's <contact> (Thorsten Schramm) is not carried") && log.contains("--keep-contact carries it"), "{log}");

        // --keep-contact: the spec's contact object, every param, the umlaut decoded.
        let kept = dir.join("kept.mzpeak");
        let log = run(&kept, &["--keep-contact"], &[]);
        assert!(log.contains("--keep-contact: 1 contact(s) of the header carried (Thorsten Schramm)"), "{log}");
        let m = index_metadata(&kept);
        let contacts = m["file_description"]["contacts"].as_array().unwrap_or_else(|| panic!("{:#}", m["file_description"]));
        assert_eq!(contacts.len(), 1);
        let c = &contacts[0];
        assert_eq!((c["contact_name"].as_str(), c["contact_affiliation"].as_str()), (Some("Thorsten Schramm"), Some(AFFILIATION)), "{c:#}");
        assert_eq!(accessions(c), ["MS:1000586", "MS:1000590", "MS:1000587", "MS:1000588", "MS:1000589"]);
        assert_eq!(c["parameters"][4]["value"], "thorsten.schramm@example.org");
        // The rest of the block is the writer's, untouched.
        assert!(m["file_description"]["contents"].as_array().is_some_and(|c| !c.is_empty()) && m["file_description"]["source_files"].as_array().is_some_and(|s| s.len() == 2), "{:#}", m["file_description"]);
        // The config key.
        std::fs::write(dir.join("keep.yaml"), "keep_contact: true\n").unwrap();
        let by_config = dir.join("config.mzpeak");
        run(&by_config, &["--config", dir.join("keep.yaml").to_str().unwrap()], &[]);
        assert_eq!(index_metadata(&by_config)["file_description"]["contacts"].as_array().map(Vec::len), Some(1));

        // The exports: the direct one under the flag, the archive's from what it holds.
        let contact_in = |mzml: &std::path::Path, expected: bool| {
            let text = std::fs::read_to_string(mzml).unwrap();
            let header = &text[..text.find("<run ").unwrap()];
            assert_eq!(header.contains("<contact>"), expected, "{}: {header}", mzml.display());
            if expected {
                let fd = &header[header.find("<fileDescription>").unwrap()..header.find("</fileDescription>").unwrap()];
                let at = fd.find("<contact>").unwrap();
                assert!(fd.contains(&format!(r#"<cvParam cvRef="MS" accession="MS:1000590" name="contact organization" value="{AFFILIATION}"/>"#)), "{fd}");
                for acc in ["MS:1000586", "MS:1000590", "MS:1000587", "MS:1000588", "MS:1000589"] {
                    assert_eq!(fd[at..].matches(&format!("accession=\"{acc}\"")).count(), 1, "{acc}: {fd}");
                }
                assert!(fd.find("</fileContent>").is_some_and(|c| c < at) && fd.find("</sourceFileList>").is_none_or(|s| s < at), "after the content and the source files: {fd}");
                assert_eq!(header.matches("<contact>").count(), 1, "one contact");
            }
            // The index still points at its elements.
            for (at, _) in text.match_indices("<offset idRef=\"") {
                let rest = &text[at..];
                let n: usize = rest.split_once("\">").unwrap().1.split_once('<').unwrap().0.parse().unwrap();
                let element = text[n..].trim_start();
                assert!(element.starts_with("<spectrum ") || element.starts_with("<chromatogram "), "{}: offset {n}", mzml.display());
            }
            let n: usize = text.split_once("<indexListOffset>").unwrap().1.split_once('<').unwrap().0.parse().unwrap();
            assert!(text[n..].trim_start().starts_with("<indexList "));
        };
        let direct = dir.join("direct.mzML");
        run(&direct, &["--keep-contact"], &[]);
        contact_in(&direct, true);
        let direct_plain = dir.join("direct_plain.mzML");
        let log = run(&direct_plain, &[], &[]);
        contact_in(&direct_plain, false);
        assert!(log.contains("is not carried"), "{log}");
        for (archive, expected) in [(&kept, true), (&plain, false)] {
            let mzml = dir.join(format!("{}.mzML", archive.file_stem().unwrap().to_str().unwrap()));
            let (ok, _, err) = run_bin(&[archive.as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{err}");
            contact_in(&mzml, expected);
        }
        // An mzML export with the contact reads as mzML, and the round trip keeps it under the flag.
        let reader = super::MZReaderType::<_, CentroidPeak, DeconvolutedPeak>::open_path(&direct).unwrap();
        assert_eq!(reader.len(), 9);
        let back = dir.join("back.mzpeak");
        let (ok, _, err) = run_bin(&[direct.as_os_str(), "-o".as_ref(), back.as_os_str(), "--force".as_ref(), "--keep-contact".as_ref()], &[]);
        assert!(ok, "{err}");
        assert_eq!(index_metadata(&back)["file_description"]["contacts"][0]["contact_name"], "Thorsten Schramm");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A 2 × 2 processed-mode profile imzML written for the test: three m/z (64-bit float) and three
    /// integer intensities of `width` bytes per spectrum, the intensity array typed by the cvParam
    /// `type_param`. The `.ibd`'s SHA-1 is stated. The intensities of spectrum `k` are `base + 10 k
    /// + j`, `base` beyond 32 bits for the 8-byte width.
    fn integer_imzml(dir: &std::path::Path, name: &str, type_param: &str, width: usize) -> (std::path::PathBuf, Vec<Vec<i64>>) {
        use sha1::{Digest, Sha1};
        let template = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let float32 = r#"<cvParam cvRef="MS" accession="MS:1000521" name="32-bit float"/>"#;
        let head = &template[..template.find("<spectrumList").unwrap()];
        assert!(head.contains(float32) && head.contains("fd5c5dae18095ba7ab55a6ad1bd1175180b292a8"));
        let base: i64 = if width == 8 { 5_000_000_000 } else { 1_000 };
        let intensities: Vec<Vec<i64>> = (0..4).map(|k| (0..3).map(|j| base + 10 * k + j).collect()).collect();
        // The UUID the header states, then each spectrum's m/z and intensities.
        let mut ibd: Vec<u8> = vec![0x1a, 0x2b, 0x3c, 0x4d, 0x5e, 0x6f, 0x70, 0x81, 0x92, 0x03, 0xb4, 0xc5, 0xd6, 0xe7, 0xf8, 0xa9];
        let mut spectra = String::new();
        let array = |group: &str, offset: usize, bytes: usize| {
            format!(
                r#"<binaryDataArray encodedLength="0"><referenceableParamGroupRef ref="{group}"/>
            <cvParam cvRef="IMS" accession="IMS:1000103" name="external array length" value="3"/>
            <cvParam cvRef="IMS" accession="IMS:1000102" name="external offset" value="{offset}"/>
            <cvParam cvRef="IMS" accession="IMS:1000104" name="external encoded length" value="{bytes}"/>
            <binary/></binaryDataArray>"#
            )
        };
        for (k, row) in intensities.iter().enumerate() {
            let mz_at = ibd.len();
            for j in 0..3 {
                ibd.extend((100.0 + 50.0 * j as f64 + k as f64).to_le_bytes());
            }
            let intensity_at = ibd.len();
            for &v in row {
                if width == 8 { ibd.extend(v.to_le_bytes()) } else { ibd.extend((v as i32).to_le_bytes()) }
            }
            spectra.push_str(&format!(
                r#"<spectrum id="Scan={}" defaultArrayLength="0" index="{k}">
        <referenceableParamGroupRef ref="spectrum1"/>
        <scanList count="1"><cvParam cvRef="MS" accession="MS:1000795" name="no combination"/>
          <scan>{}</scan></scanList>
        <binaryDataArrayList count="2">{}{}</binaryDataArrayList></spectrum>
"#,
                k + 1,
                position(k % 2 + 1, k / 2 + 1),
                array("mzArray", mz_at, 24),
                array("intensityArray", intensity_at, 3 * width),
            ));
        }
        let sha1: String = Sha1::digest(&ibd).iter().map(|b| format!("{b:02x}")).collect();
        let text = format!(
            "{}<spectrumList count=\"4\" defaultDataProcessingRef=\"dp1\">\n{spectra}</spectrumList></run></mzML>\n",
            head.replace(float32, type_param)
                .replace("fd5c5dae18095ba7ab55a6ad1bd1175180b292a8", &sha1)
                .replace(r#"accession="MS:1000127" name="centroid spectrum""#, r#"accession="MS:1000128" name="profile spectrum""#)
        );
        std::fs::write(dir.join(format!("{name}.ibd")), ibd).unwrap();
        let path = dir.join(format!("{name}.imzML"));
        std::fs::write(&path, text).unwrap();
        (path, intensities)
    }

    /// An imzML typing its intensity arrays with the imaging vocabulary's obsolete `IMS:1000141`
    /// ("32-bit integer") or `IMS:1000142` ("64-bit integer") panicked the converter through 0.16.0
    /// ("not implemented: intensity_unknown_dc", no archive): mzdata maps only the PSI-MS terms to a
    /// data type. They are read as `MS:1000519` / `MS:1000522`, declared, and give the archive the
    /// PSI-MS terms give; the mzML export reads them the same way. A type no rule maps is an error
    /// naming the spectrum and the array, not a panic — profile or centroid, archive or mzML export
    /// (the centroid archive and both exports still panicked after the profile case was an error).
    #[test]
    fn imzml_obsolete_integer_type_terms_are_read_as_psi_ms() {
        use mzpeak_prototyping::MzPeakReader;
        let dir = scratch("imzml-integer-types");
        const DECLARED: &str = super::imaging::INTEGER_TYPE_AS_PSI_MS;
        // The converter's private copies of an input's header in the temp dir (`fresh_temp`:
        // `.mzpc-utf8-…` for the template's Latin-1, `.mzpc-ims-<the converter's pid>-<n>-<stem>`
        // for the obsolete terms), by the input's stem — the pid is the spawned binary's, not this
        // process's.
        let copies = |stem: &str| -> std::collections::BTreeSet<std::ffi::OsString> {
            fs::read_dir(std::env::temp_dir())
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .filter(|n| n.to_str().is_some_and(|n| n.starts_with(".mzpc-") && n.ends_with(&format!("-{stem}"))))
                .collect()
        };
        let stored = |archive: &std::path::Path| -> Vec<(BinaryDataArrayType, Vec<i64>)> {
            let mut r = MzPeakReader::new(archive).unwrap();
            (0..4)
                .map(|i| {
                    let s = r.get_spectrum(i).unwrap();
                    let a = s.arrays.as_ref().unwrap().get(&ArrayType::IntensityArray).unwrap().clone();
                    (a.dtype, a.to_i64().unwrap().to_vec())
                })
                .collect()
        };
        for (width, ims, ms, dtype) in [
            (4, r#"<cvParam cvRef="IMS" accession="IMS:1000141" name="32-bit integer" value=""/>"#, r#"<cvParam cvRef="MS" accession="MS:1000519" name="32-bit integer"/>"#, BinaryDataArrayType::Int32),
            (8, r#"<cvParam cvRef="IMS" accession="IMS:1000142" name="64-bit integer" value=""/>"#, r#"<cvParam cvRef="MS" accession="MS:1000522" name="64-bit integer"/>"#, BinaryDataArrayType::Int64),
        ] {
            let mut archives = Vec::new();
            for (name, term, obsolete) in [(format!("ims{width}"), ims, true), (format!("ms{width}"), ms, false)] {
                let (src, intensities) = integer_imzml(&dir, &name, term, width);
                let out = dir.join(format!("{name}.mzpeak"));
                let before = copies(&name);
                let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
                assert!(ok && !err.contains("panicked"), "{name}: {err}");
                let m = index_metadata(&out);
                assert_eq!(m["transformations"].to_string().contains(DECLARED), obsolete, "{name}: {:#}", m["transformations"]);
                assert_eq!(err.contains("obsolete IMS:1000141/142"), obsolete, "{name}: {err}");
                assert_eq!(m["imaging"]["provenance"]["ibd_checksum"], "verified", "{name}");
                let got = stored(&out);
                assert_eq!(got.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(), intensities, "{name}");
                archives.push(got);
                // The reader's copy of the header is removed with the run.
                assert_eq!(copies(&name), before, "{name}: a copy of the header was left behind");
                if obsolete {
                    let mzml = dir.join(format!("{name}.mzML"));
                    let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), mzml.as_os_str(), "--force".as_ref()], &[]);
                    assert!(ok && err.contains("obsolete IMS:1000141/142"), "{name}: {err}");
                    let text = fs::read_to_string(&mzml).unwrap();
                    assert!(text.contains(&format!("{}-bit integer", width * 8)) && !text.contains("IMS:100014"), "{name}: the export types the array");
                }
            }
            assert_eq!(archives[0], archives[1], "{width} bytes: the obsolete term stores what the PSI-MS term stores");
            assert!(archives[0].iter().all(|(d, _)| *d == dtype), "{:?}", archives[0]);
        }

        // The same spectra declared centroid take the writer's other path, the peaks facet.
        let centroid = |src: &std::path::Path| {
            let text = fs::read_to_string(src).unwrap();
            assert!(text.contains(r#"accession="MS:1000128" name="profile spectrum""#));
            fs::write(src, text.replace(r#"accession="MS:1000128" name="profile spectrum""#, r#"accession="MS:1000127" name="centroid spectrum""#)).unwrap();
        };
        let (src, _) = integer_imzml(&dir, "ims4_centroid", r#"<cvParam cvRef="IMS" accession="IMS:1000141" name="32-bit integer" value=""/>"#, 4);
        centroid(&src);
        let out = dir.join("ims4_centroid.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok && !err.contains("panicked"), "{err}");
        assert!(index_metadata(&out)["transformations"].to_string().contains(DECLARED));

        // A type term nothing maps: an error that names the spectrum and the array, no output and
        // no copy left behind (the panic left the UTF-8 one) — profile and centroid, to an archive
        // and to mzML.
        for kind in ["profile", "centroid"] {
            let name = format!("untyped_{kind}");
            let (src, _) = integer_imzml(&dir, &name, r#"<cvParam cvRef="IMS" accession="IMS:1000143" name="16-bit integer"/>"#, 4);
            if kind == "centroid" {
                centroid(&src);
            }
            for ext in ["mzpeak", "mzML"] {
                let out = dir.join(format!("{name}.{ext}"));
                let before = copies(&name);
                let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
                assert!(!ok && !err.contains("panicked") && !out.exists(), "{name} to {ext}: {err}");
                assert_eq!(copies(&name), before, "{name} to {ext}: a copy of the header was left behind");
                assert!(err.contains("error: converting") && err.contains("spectrum 0 (Scan=1): the intensity array states no data type the reader knows"), "{name} to {ext}: {err}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// An imaging source that states no scan start time is stored with time 0 on every spectrum
    /// (mzdata's default; a null time is a question for the core spec). The marker says which it is:
    /// "not stated" when no spectrum states `MS:1000016`, "as stated" otherwise — a stated 0 included.
    #[test]
    fn the_imaging_marker_says_whether_times_are_stated() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        assert!(!base.contains("MS:1000016"));
        let dir = scratch("imzml-times");
        let time_of = |name: &str, imzml: String| -> serde_json::Value {
            let src = dir.join(format!("{name}.imzML"));
            std::fs::write(&src, imzml).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            index_metadata(&out)["imaging"]["provenance"]["time"].clone()
        };
        let timed = |value: &str| {
            let mut k = 0;
            let mut out = String::new();
            for part in base.split_inclusive("<scan>") {
                out.push_str(part);
                if part.ends_with("<scan>") {
                    k += 1;
                    let v = value.replace("{k}", &k.to_string());
                    out.push_str(&format!(r#"<cvParam cvRef="MS" accession="MS:1000016" name="scan start time" value="{v}" unitCvRef="UO" unitAccession="UO:0000031" unitName="minute"/>"#));
                }
            }
            out
        };
        assert_eq!(time_of("untimed", base.clone()), "not stated by the source; index is the source list order");
        assert_eq!(time_of("timed", timed("0.{k}")), "as stated");
        assert_eq!(time_of("zero", timed("0")), "as stated", "a stated 0 is stated");
        // An mzML with positions is marked the same way (the SWATH run states its times).
        let dir2 = scratch("mzml-times");
        let src = swath_variant(&dir2, "timed", "", |k| position(k % 20 + 1, k / 20 + 1));
        let out = dir2.join("timed.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        assert_eq!(index_metadata(&out)["imaging"]["provenance"]["time"], "as stated");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    /// A Bruker MALDI imaging run straight from the `.d` (HUPO-PSI/mzPeak-specification#23): a
    /// synthetic TSF in WAL mode, like the issue author's, with a `MaldiFrameInfo` table. The frames'
    /// raster indices land in the same position columns the imzML path writes, shifted so the
    /// smallest is 1 (declared, origin recorded); the archive is marked imaging, names the IMS
    /// vocabulary, states the grid and says where its pixel size came from; and the conversion leaves
    /// the `.d` exactly as it found it (no `-shm` / `-wal`).
    ///
    /// Frame 4 is empty (`NumPeaks = 0`) and keeps its pixel; frame 5 has no `MaldiFrameInfo` row
    /// and gets a null position, counted and warned about once — through 0.16.0 with no trace. Each
    /// positioned frame's scan states its `RegionNumber`.
    #[test]
    fn bruker_maldi_tsf_carries_its_pixel_positions() {
        use arrow::array::{Array, UInt32Array};
        let dir = scratch("maldi-tsf");
        let dot_d = dir.join("imaging.d");
        std::fs::create_dir_all(&dot_d).unwrap();
        // tsf_bin: per frame an 8-byte [padded][compressed] header, then zstd([tof f64 × n][intensity f32 × n]).
        let mut bin = Vec::new();
        let mut frames = Vec::new();
        for (id, n) in [(1i64, 3usize), (2, 2), (3, 4), (4, 0), (5, 2)] {
            let mut raw = Vec::new();
            for k in 0..n {
                raw.extend_from_slice(&(1000.0 * (k + 1) as f64 + id as f64).to_le_bytes());
            }
            for k in 0..n {
                raw.extend_from_slice(&(10.0 * (k + 1) as f32).to_le_bytes());
            }
            let z = zstd::encode_all(&raw[..], 3).unwrap();
            let offset = bin.len();
            bin.extend_from_slice(&((z.len() + 8) as u32).to_le_bytes());
            bin.extend_from_slice(&(z.len() as u32).to_le_bytes());
            bin.extend_from_slice(&z);
            frames.push(format!("({id}, {}, 0, '+', {n}, {offset})", id as f64 * 0.5));
        }
        std::fs::write(dot_d.join("analysis.tsf_bin"), &bin).unwrap();
        let db = rusqlite::Connection::open(dot_d.join("analysis.tsf")).unwrap();
        db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)).unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE GlobalMetadata (Key TEXT, Value TEXT);
             INSERT INTO GlobalMetadata VALUES ('MzAcqRangeLower', '100'), ('MzAcqRangeUpper', '1000'),
                                               ('DigitizerNumSamples', '100000'), ('AcquisitionSoftware', 'timsControl');
             CREATE TABLE Frames (Id INTEGER PRIMARY KEY, Time REAL, MsMsType INTEGER, Polarity TEXT, NumPeaks INTEGER, TimsId INTEGER);
             INSERT INTO Frames VALUES {};
             CREATE TABLE MaldiFrameInfo (Frame INTEGER PRIMARY KEY, Chip INTEGER, SpotName TEXT, RegionNumber INTEGER,
                                          XIndexPos INTEGER, YIndexPos INTEGER, BeamScanSizeX REAL, BeamScanSizeY REAL);
             INSERT INTO MaldiFrameInfo VALUES (1, 0, 'R00X669Y700', 0, 669, 700, 20.0, 20.0),
                                               (2, 0, 'R00X670Y700', 0, 670, 700, 20.0, 20.0),
                                               (3, 0, 'R01X837Y812', 1, 837, 812, 20.0, 20.0),
                                               (4, 0, 'R01X836Y812', 1, 836, 812, 20.0, 20.0);",
            frames.join(", ")
        ))
        .unwrap();
        drop(db);
        let before: std::collections::BTreeSet<_> = std::fs::read_dir(&dot_d).unwrap().map(|e| e.unwrap().file_name()).collect();

        let out = dir.join("imaging.mzpeak");
        let (ok, _, err) = run_bin(&[dot_d.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let after: std::collections::BTreeSet<_> = std::fs::read_dir(&dot_d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(before, after, "the conversion wrote into the .d");
        assert_eq!(err.matches("1 of 5 frames have no raster position").count(), 1, "warned, once: {err}");

        let m = index_metadata(&out);
        assert!(m["cv_list"].to_string().contains("\"IMS\""), "{:#}", m["cv_list"]);
        assert_eq!(m["bruker_maldi"]["x_index"], serde_json::json!([669, 837]), "{:#}", m["bruker_maldi"]);
        assert_eq!(m["bruker_maldi"]["regions"].as_array().unwrap().len(), 2);
        assert_eq!((&m["bruker_maldi"]["frames_with_position"], &m["bruker_maldi"]["frames_without_position"]), (&serde_json::json!(4), &serde_json::json!(1)));
        assert!(m["transformations"].to_string().contains(super::bruker_maldi::PIXEL_FROM_BEAM));
        assert!(m["transformations"].to_string().contains(super::bruker_maldi::SHIFTED_TO_BASE_1));
        let grid = |acc: &str| m["scan_settings_list"][0]["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == acc).unwrap().clone();
        assert_eq!((grid("IMS:1000046")["value"].clone(), grid("IMS:1000046")["unit"].clone()), (serde_json::json!(20.0), serde_json::json!("UO:0000017")));
        assert_eq!((grid("IMS:1000042")["value"].clone(), grid("IMS:1000043")["value"].clone()), (serde_json::json!(169), serde_json::json!(113)));
        let img = &m["imaging"];
        assert_eq!((&img["is_imaging"], &img["coordinate_base"]), (&serde_json::json!(true), &serde_json::json!(1)), "{img:#}");
        assert_eq!(img["pixel_count"], serde_json::json!({"x": 169, "y": 113}));
        assert_eq!(img["pixel_count_source"], "observed_max", "the counts are the shifted span");
        assert_eq!(img["position_offset"], serde_json::json!({"x": 668, "y": 699}), "{img:#}");

        let mut zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let mut scans = Vec::new();
        zip.by_name("spectra_metadata_scans.parquet").unwrap().read_to_end(&mut scans).unwrap();
        let batches: Vec<_> = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(scans))
            .unwrap()
            .build()
            .unwrap()
            .map(|b| b.unwrap())
            .collect();
        let col = |name: &str| -> Vec<u32> {
            batches
                .iter()
                .flat_map(|b| {
                    let a = b.column_by_name(name).unwrap_or_else(|| panic!("no {name} in {:?}", b.schema()));
                    let a = a.as_any().downcast_ref::<UInt32Array>().unwrap();
                    (0..a.len()).filter(|&i| a.is_valid(i)).map(|i| a.value(i)).collect::<Vec<_>>()
                })
                .collect()
        };
        assert_eq!(col("position_x"), vec![1, 2, 169, 168]);
        assert_eq!(col("position_y"), vec![1, 1, 113, 113]);
        let rows = scan_positions(&out).unwrap();
        assert_eq!(rows[3], (Some(168), Some(113)), "the empty frame keeps its pixel");
        assert_eq!(rows[4], (None, None), "the frame without a MaldiFrameInfo row has none");
        // Each positioned frame's region, in the scan's parameter list; none on the row-less frame.
        let regions: Vec<Option<i64>> = batches
            .iter()
            .flat_map(|b| {
                use arrow::array::{Int64Array, LargeListArray, LargeStringArray, StructArray};
                let params = b.column_by_name("parameters").unwrap().as_any().downcast_ref::<LargeListArray>().unwrap().clone();
                (0..params.len())
                    .map(|i| {
                        let row = params.value(i);
                        let row = row.as_any().downcast_ref::<StructArray>().unwrap();
                        let name = row.column_by_name("name").unwrap().as_any().downcast_ref::<LargeStringArray>().unwrap();
                        let value = row.column_by_name("value").unwrap().as_any().downcast_ref::<StructArray>().unwrap();
                        let int = value.column_by_name("integer").unwrap().as_any().downcast_ref::<Int64Array>().unwrap();
                        let hit: Vec<i64> = (0..row.len()).filter(|&k| name.value(k) == super::bruker_maldi::REGION_PARAM).map(|k| int.value(k)).collect();
                        assert!(hit.len() <= 1, "one region per scan");
                        assert!((0..row.len()).all(|k| name.value(k) != super::bruker_maldi::REGION_PARAM || row.column_by_name("accession").unwrap().is_null(k)), "no accession");
                        hit.first().copied()
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(regions, [Some(0), Some(0), Some(1), Some(1), None]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The FlexImaging sequence's image (owner decision D8): a `.d` whose `.mis` names an
    /// `<ImageFile>` beside it — MSV000088438's TDF sequence, its 13 extreme spots as the frames —
    /// embeds the image as `images/image_0000.png` with the teach-point affine (the auditors'
    /// all-spot matrix within 1e-4 MS px over the whole image), `registration_quality:
    /// teach_points`, and the registration record (teach points, reference point and its raster
    /// node) in the entry and in the `bruker_maldi` block. Without the image file: one warning, no
    /// member, the registration kept for a later `--image`. Without teach points: no image, the
    /// reason recorded. Through 0.16.0 no lane embedded the sequence's image.
    #[test]
    fn a_fleximaging_sequence_image_is_embedded_with_its_teach_point_registration() {
        use crate::mis_registration::{apply, tests::TDF};
        use serde_json::json;
        let dir = scratch("maldi-mis-image");
        let build = |tag: &str, mis: &str, with_image: bool| -> (std::path::PathBuf, String) {
            let d = dir.join(tag);
            let dot_d = d.join("run.d");
            fs::create_dir_all(&dot_d).unwrap();
            // tsf_bin: per frame an 8-byte [padded][compressed] header, then zstd([tof f64 × n][intensity f32 × n]).
            let (mut bin, mut frames, mut rows) = (Vec::new(), Vec::new(), Vec::new());
            for (i, (region, x, y, mx, my, name)) in TDF.rows.iter().enumerate() {
                let id = i as i64 + 1;
                let mut raw = Vec::new();
                for k in 0..2 {
                    raw.extend_from_slice(&(1000.0 * (k + 1) as f64 + id as f64).to_le_bytes());
                }
                for k in 0..2 {
                    raw.extend_from_slice(&(10.0 * (k + 1) as f32).to_le_bytes());
                }
                let z = zstd::encode_all(&raw[..], 3).unwrap();
                let offset = bin.len();
                bin.extend_from_slice(&((z.len() + 8) as u32).to_le_bytes());
                bin.extend_from_slice(&(z.len() as u32).to_le_bytes());
                bin.extend_from_slice(&z);
                frames.push(format!("({id}, {}, 0, '+', 2, {offset})", id as f64 * 0.5));
                rows.push(format!("({id}, 0, '{name}', {region}, {x}, {y}, {mx}, {my})"));
            }
            fs::write(dot_d.join("analysis.tsf_bin"), &bin).unwrap();
            let db = rusqlite::Connection::open(dot_d.join("analysis.tsf")).unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE GlobalMetadata (Key TEXT, Value TEXT);
                 INSERT INTO GlobalMetadata VALUES ('MzAcqRangeLower', '100'), ('MzAcqRangeUpper', '1000'),
                                                   ('DigitizerNumSamples', '100000'), ('AcquisitionSoftware', 'timsControl');
                 CREATE TABLE Frames (Id INTEGER PRIMARY KEY, Time REAL, MsMsType INTEGER, Polarity TEXT, NumPeaks INTEGER, TimsId INTEGER);
                 INSERT INTO Frames VALUES {};
                 CREATE TABLE MaldiFrameInfo (Frame INTEGER PRIMARY KEY, Chip INTEGER, SpotName TEXT, RegionNumber INTEGER,
                                              XIndexPos INTEGER, YIndexPos INTEGER, MotorPositionX REAL, MotorPositionY REAL);
                 INSERT INTO MaldiFrameInfo VALUES {};",
                frames.join(", "),
                rows.join(", ")
            ))
            .unwrap();
            drop(db);
            fs::write(d.join("run.mis"), mis).unwrap();
            if with_image {
                // A PNG header stating the real photo's size; the bytes are copied, never decoded.
                let mut png = Vec::new();
                png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
                png.extend_from_slice(&13u32.to_be_bytes());
                png.extend_from_slice(b"IHDR");
                png.extend_from_slice(&8064u32.to_be_bytes());
                png.extend_from_slice(&6048u32.to_be_bytes());
                png.extend_from_slice(&[8, 2, 0, 0, 0]);
                png.extend_from_slice(&[7u8; 1000]);
                fs::write(d.join("IMG_0000.png"), &png).unwrap();
            }
            let out = d.join("run.mzpeak");
            let (ok, _, err) = run_bin(&[dot_d.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{tag}: {err}");
            (out, err)
        };
        let mis = TDF.mis.replace("IMG_0000.jpg", "IMG_0000.png");

        // The image beside the sequence: embedded first, registered, recorded twice.
        let (out, err) = build("image", &mis, true);
        assert!(!err.contains("not beside") && !err.contains("cannot be registered"), "{err}");
        assert!(zip_members(&out).contains(&"images/image_0000.png".to_string()), "{:?}", zip_members(&out));
        let m = index_metadata(&out);
        let images = m["imaging"]["images"].as_array().cloned().unwrap_or_default();
        assert_eq!(images.len(), 1, "{:#}", m["imaging"]);
        let e = &images[0];
        assert_eq!((&e["source_name"], &e["width"], &e["height"], &e["media_type"], &e["size_bytes"]), (&json!("IMG_0000.png"), &json!(8064), &json!(6048), &json!("image/png"), &json!(1029)));
        assert_eq!((&e["affine"]["registration_quality"], &e["affine"]["maps"], &e["affine"]["type"]), (&json!("teach_points"), &json!("image_px -> ms_px"), &json!("affine")));
        assert!(e["source"].as_str().unwrap().contains("run.mis"), "{e:#}");
        let matrix: Vec<f64> = e["affine"]["matrix"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        let matrix: [f64; 6] = matrix.try_into().unwrap();
        for corner in [(0.0, 0.0), (8063.0, 0.0), (0.0, 6047.0), (8063.0, 6047.0)] {
            let (ax, ay) = apply(&matrix, corner);
            let (ex, ey) = apply(&TDF.expect, corner);
            assert!((ax - ex).abs() < 1e-4 && (ay - ey).abs() < 1e-4, "{corner:?}: {:?} vs the auditors' {:?}", (ax, ay), (ex, ey));
        }
        let reg = &e["registration"];
        assert_eq!(reg["teach_points"].as_array().map(Vec::len), Some(3));
        assert_eq!(reg["teach_points"][0], json!({"image_px": [1204.0, 778.0], "stage_um": [-22965.0, 15855.0]}));
        assert_eq!(reg["reference_point"], json!({"image_px": [1204.0, 778.0], "raster_index": [9, 6]}));
        assert_eq!((&reg["matrix"], &reg["sequence"], &reg["spots_checked"]), (&e["affine"]["matrix"], &json!("run.mis"), &json!(13)));
        assert_eq!(m["bruker_maldi"]["registration"], *reg, "the block keeps the same record");
        assert_eq!(m["bruker_maldi"]["sequence_image"], json!({"file": "IMG_0000.png", "found": true, "other_images": [{"file": "IMG_1390.jpg", "found": false}]}));
        assert!(m["bruker_maldi"]["not_registered"].is_null());
        assert_eq!(m["imaging"]["pixel_size_um"], json!({"x": 1000.0, "y": 1000.0}), "the raster step, as before");
        let listed = zip_members(&out).iter().filter(|n| n.starts_with("images/")).count();
        assert_eq!(listed, 1);

        // The image not beside the sequence: a warning, no member, the registration kept.
        let (out, err) = build("missing", &mis, false);
        assert!(!zip_members(&out).iter().any(|n| n.starts_with("images/")), "{:?}", zip_members(&out));
        assert_eq!(err.matches("names the image IMG_0000.png, which is not beside it").count(), 1, "{err}");
        let m = index_metadata(&out);
        assert!(m["imaging"]["images"].as_array().is_none_or(Vec::is_empty), "{:#}", m["imaging"]);
        assert_eq!(m["bruker_maldi"]["sequence_image"]["found"], false);
        assert_eq!(m["bruker_maldi"]["registration"]["reference_point"]["raster_index"], json!([9, 6]), "kept for a later --image");

        // A sequence without teach points: the image is beside it, but no image goes in.
        let bare: String = mis.lines().filter(|l| !l.contains("TeachPoint") && !l.contains("ReferencePoint")).collect::<Vec<_>>().join("\r\n");
        let (out, err) = build("noteach", &bare, true);
        assert!(!zip_members(&out).iter().any(|n| n.starts_with("images/")), "{:?}", zip_members(&out));
        assert_eq!(err.matches("which is not embedded: it cannot be registered on the pixel grid").count(), 1, "{err}");
        let m = index_metadata(&out);
        assert!(m["bruker_maldi"]["registration"].is_null(), "{:#}", m["bruker_maldi"]);
        assert!(m["bruker_maldi"]["not_registered"].as_str().unwrap().contains("0 teach point(s)"), "{}", m["bruker_maldi"]["not_registered"]);
        assert_eq!(m["bruker_maldi"]["sequence_image"]["found"], true);
        assert_eq!(m["imaging"]["pixel_size_um"], json!({"x": 1000.0, "y": 1000.0}), "the sequence is still used for the step and the names");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Each scan row's `(position_x, position_y)`, `None` for a null; `None` for the whole when the
    /// archive has no position columns.
    fn scan_positions(archive: &std::path::Path) -> Option<Vec<(Option<u32>, Option<u32>)>> {
        use arrow::array::{Array, UInt32Array};
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let mut scans = Vec::new();
        zip.by_name("spectra_metadata_scans.parquet").unwrap().read_to_end(&mut scans).unwrap();
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(scans)).unwrap().build().unwrap();
        let mut rows = Vec::new();
        for b in reader {
            let b = b.unwrap();
            let col = |name: &str| Some(b.column_by_name(name)?.as_any().downcast_ref::<UInt32Array>().unwrap().clone());
            let (x, y) = (col("position_x")?, col("position_y")?);
            rows.extend((0..x.len()).map(|i| (x.is_valid(i).then(|| x.value(i)), y.is_valid(i).then(|| y.value(i)))));
        }
        Some(rows)
    }

    /// The SWATH example as a plain mzML under `dir`, with `header` placed before the instrument
    /// configurations and `scan(k)` as the first children of spectrum k's `<scan>`.
    fn swath_variant(dir: &std::path::Path, name: &str, header: &str, scan: impl Fn(usize) -> String) -> std::path::PathBuf {
        let mut text = String::new();
        flate2::read::GzDecoder::new(fs::File::open(SWATH_GZ).unwrap()).read_to_string(&mut text).unwrap();
        let mut parts = text.split("<scan>");
        let mut out = parts.next().unwrap().replacen("<instrumentConfigurationList", &format!("{header}<instrumentConfigurationList"), 1);
        for (k, rest) in parts.enumerate() {
            out.push_str("<scan>");
            out.push_str(&scan(k));
            out.push_str(rest);
        }
        let path = dir.join(format!("{name}.mzML"));
        fs::write(&path, out).unwrap();
        path
    }

    fn position(x: impl std::fmt::Display, y: impl std::fmt::Display) -> String {
        format!(
            r#"<cvParam cvRef="IMS" accession="IMS:1000050" name="position x" value="{x}"/><cvParam cvRef="IMS" accession="IMS:1000051" name="position y" value="{y}"/>"#
        )
    }

    /// Review 2026-09-30 B9: `--tof-grid on|auto` used to take an imaging mzML down the TOF-grid lane
    /// (the SWATH run's fit passes), which has no imaging handling: no position columns, no IMS
    /// entry, no marker. An imaging run now skips the grid, with a warning, and keeps its imaging.
    #[test]
    fn tof_grid_skips_an_imaging_run() {
        let dir = scratch("tofgrid-imaging");
        let src = swath_variant(&dir, "imaging_swath", "", |k| position(k % 20 + 1, k / 20 + 1));
        for mode in ["on", "auto"] {
            let out = dir.join(format!("{mode}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--tof-grid".as_ref(), mode.as_ref()], &[]);
            assert!(ok, "{mode}: {err}");
            assert!(err.contains("is an imaging run"), "{mode}: {err}");
            let m = index_metadata(&out);
            assert!(!m["transformations"].to_string().contains("tof-grid:"), "{mode}: {:#}", m["transformations"]);
            assert_eq!(m["imaging"]["is_imaging"], true, "{mode}: {:#}", m["imaging"]);
            assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 20, "y": 11}), "{mode}");
            assert!(m["cv_list"].to_string().contains("\"IMS\""), "{mode}");
            let rows = scan_positions(&out).expect("position columns");
            assert_eq!((rows.len(), rows[0], rows[200]), (201, (Some(1), Some(1)), (Some(1), Some(11))), "{mode}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// An mzML with positions is not run through the pixel-size rule (the imzML lane's), so a lone
    /// `IMS:1000046` in its scan settings is untested — the "pixel size" of an old header is an
    /// area. The marker's default for a lone x must not reach it: it reported `pixel_size_um`
    /// {2500, 2500} for the header the imzML lane drops as `one value, untestable`. The scan
    /// settings stay as stated and the marker states no size; x and y both stated still give one.
    #[test]
    fn an_mzml_lone_pixel_size_is_not_given_to_y() {
        let dir = scratch("mzml-lone-pixel-size");
        let counts = r#"<cvParam cvRef="IMS" accession="IMS:1000042" name="max count of pixels x" value="20"/><cvParam cvRef="IMS" accession="IMS:1000043" name="max count of pixels y" value="20"/>"#;
        let size = |acc: &str, name: &str, value: &str| format!(r#"<cvParam cvRef="IMS" accession="{acc}" name="{name}" value="{value}" unitCvRef="UO" unitAccession="UO:0000017" unitName="micrometer"/>"#);
        let convert = |name: &str, sizes: String| -> serde_json::Value {
            let header = format!(r#"<scanSettingsList count="1"><scanSettings id="ss1">{counts}{sizes}</scanSettings></scanSettingsList>"#);
            let src = swath_variant(&dir, name, &header, |k| position(k % 20 + 1, k / 20 + 1));
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            index_metadata(&out)
        };
        let m = convert("lone", size("IMS:1000046", "pixel size", "2500"));
        assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 20, "y": 20}), "{:#}", m["imaging"]);
        assert!(m["imaging"].get("pixel_size_um").is_none(), "an untested lone x: {:#}", m["imaging"]);
        assert_eq!(m["imaging"]["provenance"]["pixel_size"], "as stated");
        let params = m["scan_settings_list"][0]["parameters"].as_array().unwrap();
        let x = params.iter().find(|p| p["accession"] == "IMS:1000046").expect("the stated size stays");
        assert_eq!((&x["name"], &x["value"]), (&serde_json::json!("pixel size"), &serde_json::json!(2500)), "as stated: {x:#}");
        assert!(!params.iter().any(|p| p["accession"] == "IMS:1000047") && m.get("imaging_pixel_size").is_none(), "{params:#?}");

        let m = convert("both", size("IMS:1000046", "pixel size (x)", "50") + &size("IMS:1000047", "pixel size y", "40"));
        assert_eq!(m["imaging"]["pixel_size_um"], serde_json::json!({"x": 50.0, "y": 40.0}), "{:#}", m["imaging"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Review 2026-09-30 B11: positions stated only on spectra the six probes skip (201 spectra,
    /// probes every 33rd) are found by the full-input search: the columns, the grid counted from
    /// them into a scan settings entry the input did not have, the marker, the IMS entry. When no
    /// stated position is a pixel index, nothing is marked imaging, but the IMS entry stays: the
    /// position columns' mappings name IMS terms (conformance rule 3).
    #[test]
    fn positions_beyond_the_probes_are_found() {
        let dir = scratch("unsampled-positions");
        let src = swath_variant(&dir, "unsampled", "", |k| if k == 1 || k == 2 { position(k + 3, k) } else { String::new() });
        let out = dir.join("unsampled.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let m = index_metadata(&out);
        let img = &m["imaging"];
        assert_eq!((&img["is_imaging"], &img["pixel_count"]), (&serde_json::json!(true), &serde_json::json!({"x": 5, "y": 2})), "{img:#}");
        assert_eq!(img["pixel_count_source"], "observed_max");
        assert!(m["transformations"].to_string().contains(super::imaging::COUNT_FROM_POSITIONS));
        assert_eq!(m["scan_settings_list"].as_array().unwrap().len(), 1, "{:#}", m["scan_settings_list"]);
        assert!(m["cv_list"].to_string().contains("\"IMS\""));
        let rows = scan_positions(&out).expect("position columns");
        let set: Vec<(usize, (Option<u32>, Option<u32>))> = rows.into_iter().enumerate().filter(|(_, r)| r.0.is_some() || r.1.is_some()).collect();
        assert_eq!(set, [(1, (Some(4), Some(1))), (2, (Some(5), Some(2)))]);

        // Stated, but not one of them a pixel index: removed and declared, no marker; the empty
        // columns' IMS mappings keep the IMS entry.
        let src = swath_variant(&dir, "invalid", "", |k| if k == 1 { position(0, 1) } else { String::new() });
        let out = dir.join("invalid.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let m = index_metadata(&out);
        assert!(m.get("imaging").is_none(), "{:#}", m["imaging"]);
        let mut index = String::new();
        zip::ZipArchive::new(fs::File::open(&out).unwrap()).unwrap().by_name("mzpeak_index.json").unwrap().read_to_string(&mut index).unwrap();
        assert!(index.contains(r#""accession":"IMS:1000050""#) || index.contains(r#""accession": "IMS:1000050""#), "{index}");
        assert_eq!(m["cv_list"].as_array().unwrap().iter().filter(|c| c["id"] == "IMS").count(), 1, "{:#}", m["cv_list"]);
        assert!(m["transformations"].to_string().contains(super::imaging::INVALID_POSITION_DROPPED), "{:#}", m["transformations"]);
        assert!(scan_positions(&out).unwrap().iter().all(|r| *r == (None, None)));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Each scan row's `position_z`; `None` for the whole when the archive has no such column.
    fn scan_position_z(archive: &std::path::Path) -> Option<Vec<Option<u32>>> {
        use arrow::array::{Array, UInt32Array};
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let mut scans = Vec::new();
        zip.by_name("spectra_metadata_scans.parquet").unwrap().read_to_end(&mut scans).unwrap();
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(scans)).unwrap().build().unwrap();
        let mut rows = Vec::new();
        for b in reader {
            let b = b.unwrap();
            let z = b.column_by_name("position_z")?.as_any().downcast_ref::<UInt32Array>().unwrap().clone();
            rows.extend((0..z.len()).map(|i| z.is_valid(i).then(|| z.value(i))));
        }
        Some(rows)
    }

    /// A position z stated only on spectra the probes skip, in a run whose probes state x/y: found
    /// by the same byte search, so it gets its `position_z` column (it used to stay a generic scan
    /// param) — an mzML (spectrum 1 of 201) and an imzML (spectrum 7 of 9; the probes read 0–5).
    #[test]
    fn a_z_beyond_the_probes_gets_its_column() {
        let dir = scratch("unsampled-z");
        let z = r#"<cvParam cvRef="IMS" accession="IMS:1000052" name="position z" value="2"/>"#;
        let src = swath_variant(&dir, "z_unsampled", "", |k| position(k % 20 + 1, k / 20 + 1) + if k == 1 { z } else { "" });
        let out = dir.join("z_unsampled.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let zs = scan_position_z(&out).expect("a position_z column");
        assert_eq!((zs.len(), zs[1], zs.iter().flatten().count()), (201, Some(2), 1));

        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let y7 = r#"<cvParam cvRef="IMS" accession="IMS:1000050" name="position x" value="2"/>
            <cvParam cvRef="IMS" accession="IMS:1000051" name="position y" value="3"/>"#;
        assert_eq!(base.matches(y7).count(), 1);
        std::fs::write(dir.join("z.imzML"), base.replace(y7, &format!("{y7}{z}"))).unwrap();
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd"), dir.join("z.ibd")).unwrap();
        let out = dir.join("z_imzml.mzpeak");
        let (ok, _, err) = run_bin(&[dir.join("z.imzML").as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        let zs = scan_position_z(&out).expect("a position_z column");
        assert_eq!((zs.len(), zs[7], zs.iter().flatten().count()), (9, Some(2), 1));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Review 2026-09-30 B12/B13 on the imzML lane: a position that is not a pixel index leaves its
    /// scan with both columns null (it used to be null on one axis, or written as 0), declared; a
    /// position beyond the declared counts raises them, declared, with `pixel_count_source`
    /// `observed_max`; without declared counts they are derived into the entry stating the pixel size.
    #[test]
    fn imzml_positions_are_checked_against_the_grid() {
        let base = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML")).unwrap();
        let ibd = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd");
        let dir = scratch("imzml-positions");
        let convert = |name: &str, imzml: String| -> std::path::PathBuf {
            std::fs::write(dir.join(format!("{name}.imzML")), imzml).unwrap();
            std::fs::copy(ibd, dir.join(format!("{name}.ibd"))).unwrap();
            let out = dir.join(format!("{name}.mzpeak"));
            let (ok, _, err) = run_bin(&[dir.join(format!("{name}.imzML")).as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
            assert!(ok, "{name}: {err}");
            out
        };
        // Spectrum k states (k % 3 + 1, k / 3 + 1), one line each.
        let at = |k: usize, x: &str, y: &str| {
            let line = |acc: &str, axis: &str, v: String| format!(r#"<cvParam cvRef="IMS" accession="{acc}" name="position {axis}" value="{v}"/>"#);
            let old = format!("{}\n            {}", line("IMS:1000050", "x", (k % 3 + 1).to_string()), line("IMS:1000051", "y", (k / 3 + 1).to_string()));
            assert!(base.contains(&old), "{old}");
            (old, [(!x.is_empty()).then(|| line("IMS:1000050", "x", x.into())), (!y.is_empty()).then(|| line("IMS:1000051", "y", y.into()))].into_iter().flatten().collect::<Vec<_>>().join(""))
        };
        let with = |edits: &[(String, String)]| edits.iter().fold(base.clone(), |t, (old, new)| t.replace(old, new));

        let bad = convert("bad", with(&[at(0, "0", "1"), at(1, "2.5", "1"), at(2, "3", ""), at(3, "4294967296", "2")]));
        let m = index_metadata(&bad);
        assert!(m["transformations"].to_string().contains(super::imaging::INVALID_POSITION_DROPPED), "{:#}", m["transformations"]);
        assert_eq!((&m["imaging"]["pixel_count"], &m["imaging"]["pixel_count_source"]), (&serde_json::json!({"x": 3, "y": 3}), &serde_json::json!("declared")));
        let rows = scan_positions(&bad).unwrap();
        assert_eq!(&rows[..5], [(None, None), (None, None), (None, None), (None, None), (Some(2), Some(2))]);

        // A z that is no pixel index (0, −1) on every scan: only z goes, the run stays imaging.
        let z = (1..=3).fold(base.clone(), |t, v| {
            let y = format!(r#"<cvParam cvRef="IMS" accession="IMS:1000051" name="position y" value="{v}"/>"#);
            t.replace(&y, &format!(r#"{y}<cvParam cvRef="IMS" accession="IMS:1000052" name="position z" value="{}"/>"#, v as i64 - 2))
        });
        let z = convert("z", z);
        let m = index_metadata(&z);
        let applied = m["transformations"].to_string();
        assert!(applied.contains(super::imaging::INVALID_Z_DROPPED) && !applied.contains(super::imaging::INVALID_POSITION_DROPPED), "{applied}");
        assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 3, "y": 3}), "{:#}", m["imaging"]);
        assert!(scan_positions(&z).unwrap().iter().all(|r| r.0.is_some() && r.1.is_some()));
        let zs = scan_position_z(&z).expect("a position_z column");
        assert_eq!((zs.len(), zs.iter().flatten().count()), (9, 3), "z = 1 on row y = 3 is a pixel index: {zs:?}");

        let beyond = convert("beyond", with(&[at(8, "5", "3")]));
        let m = index_metadata(&beyond);
        assert!(m["transformations"].to_string().contains(super::imaging::COUNT_RAISED), "{:#}", m["transformations"]);
        assert_eq!((&m["imaging"]["pixel_count"], &m["imaging"]["pixel_count_source"]), (&serde_json::json!({"x": 5, "y": 3}), &serde_json::json!("observed_max")));
        let counts = m["scan_settings_list"][0]["parameters"].as_array().unwrap().iter().find(|p| p["accession"] == "IMS:1000042").unwrap().clone();
        assert_eq!(counts["value"], 5);

        let uncounted = base.lines().filter(|l| !l.contains("IMS:1000042") && !l.contains("IMS:1000043")).collect::<Vec<_>>().join("\n");
        let m = index_metadata(&convert("uncounted", uncounted));
        assert!(m["transformations"].to_string().contains(super::imaging::COUNT_FROM_POSITIONS));
        assert_eq!(m["scan_settings_list"].as_array().unwrap().len(), 1, "the counts join the entry stating the pixel size: {:#}", m["scan_settings_list"]);
        assert_eq!(m["imaging"]["pixel_count"], serde_json::json!({"x": 3, "y": 3}));
        assert_eq!(m["imaging"]["pixel_size_um"], serde_json::json!({"x": 100.0, "y": 100.0}));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Review 2026-09-30 B10: an optical image never makes a run imaging. The run below states pixel
    /// counts in its scan settings but no position, so the lane writes no marker: an explicit
    /// `--image` is an error (it used to invent `is_imaging: true` from the header's counts), a
    /// sibling image is skipped. On an imaging run the image joins the lane's marker.
    #[test]
    fn an_image_never_makes_a_run_imaging() {
        let dir = scratch("image-not-imaging");
        let grid = r#"<scanSettingsList count="1"><scanSettings id="ss1"><cvParam cvRef="IMS" accession="IMS:1000042" name="max count of pixels x" value="3"/><cvParam cvRef="IMS" accession="IMS:1000043" name="max count of pixels y" value="3"/></scanSettings></scanSettingsList>"#;
        let src = swath_variant(&dir, "counts_only", grid, |_| String::new());
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 4, 8, 2, 0, 0, 0]);
        let image = dir.join("slide.png");
        fs::write(&image, &png).unwrap();

        let out = dir.join("explicit.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--image".as_ref(), image.as_os_str()], &[]);
        assert!(!ok && err.contains("carries no pixel positions"), "{err}");
        assert!(!out.exists());

        fs::write(dir.join("counts_only-opticalimage.png"), &png).unwrap();
        let out = dir.join("sibling.mzpeak");
        let (ok, _, err) = run_bin(&[src.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref()], &[]);
        assert!(ok, "{err}");
        assert!(err.contains("skipping auto-discovered optical image"), "{err}");
        assert!(index_metadata(&out).get("imaging").is_none());
        assert!(!zip_members(&out).iter().any(|m| m.starts_with("images/")));

        let imzml = dir.join("grid.imzML");
        fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.imzML"), &imzml).unwrap();
        fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/imaging/Synthetic_DeclaredGrid.ibd"), dir.join("grid.ibd")).unwrap();
        let out = dir.join("imaging.mzpeak");
        let (ok, _, err) = run_bin(&[imzml.as_os_str(), "-o".as_ref(), out.as_os_str(), "--force".as_ref(), "--image".as_ref(), image.as_os_str()], &[]);
        assert!(ok, "{err}");
        let img = &index_metadata(&out)["imaging"];
        assert_eq!((&img["images"][0]["archive_path"], &img["pixel_count_source"]), (&serde_json::json!("images/image_0000.png"), &serde_json::json!("declared")), "{img:#}");

        // The filter lane holds to the same: an archive with no marker takes no image (an imaging
        // one does, tests/filter_lane.rs).
        let re = dir.join("re.mzpeak");
        let (ok, _, err) = run_bin(&[dir.join("sibling.mzpeak").as_os_str(), "-o".as_ref(), re.as_os_str(), "--force".as_ref(), "--image".as_ref(), image.as_os_str()], &[]);
        assert!(!ok && err.contains("carries no pixel positions"), "{err}");
        assert!(!re.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
