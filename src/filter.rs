//! mzPeak → mzPeak filtering (Phase 1 + Phase 2).
//!
//! A `.mzpeak` is a ZIP of Parquet facets + `mzpeak_index.json`. This module reads such an archive
//! and writes a NEW `.mzpeak` with a subset of spectra and/or a changed aux-member set, keeping every
//! facet mutually consistent. Two orthogonal capabilities land here:
//!
//!   * **Phase 1 — aux remove/inject.** `--drop-aux <glob>` drops matching ZIP members; the existing
//!     `--image`/`--sdrf` inject new members (reused verbatim from `embed_aux`; `--image` only into
//!     an imaging archive, onto its carried `metadata.imaging` grid). Pure ZIP-member add/drop +
//!     index-manifest update.
//!   * **Phase 2 — spectrum-level filters.** `--rt MIN-MAX` (keep spectra whose `spectrum.time` is in
//!     the window) and `--ms-level N[,M…]` (keep spectra whose MS level is in the set). We compute the
//!     surviving `spectrum.index` set from `spectra_metadata`, then row-filter EVERY per-spectrum
//!     facet (metadata, peaks/data, vendor trailers) down to that set. Peak columns are row-filtered,
//!     never re-valued: keeping whole spectra leaves each spectrum's per-scan/per-chunk delta chain
//!     intact. Chromatograms are truncated to the RT window, their auxiliary arrays with them (else
//!     copied). The survivors are renumbered 0..n-1 in index order, as the spec's `index` (0-based,
//!     incrementing by 1) requires, and every column that holds a spectrum index follows
//!     ([`Renumber`]); a reference to a spectrum that was filtered out is nulled. The ids stay.
//!
//! The manifest identifies facets. The declared table schema supplies the entity index and the
//! signal footer supplies array paths and units. Auxiliary members are copied by default.


use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, LargeListArray, LargeListBuilder, StructArray,
    UInt8Array, UInt8Builder, UInt32Array, UInt64Array,
};
use arrow::buffer::OffsetBuffer;
use arrow::compute::filter_record_batch;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::basic::{Compression, Encoding, ZstdLevel};
use parquet::file::metadata::{KeyValue, ParquetMetaData};
use parquet::file::properties::WriterProperties;
use parquet::file::reader::ChunkReader;

use mzpeak_prototyping::MzPeakReader;
use mzpeak_prototyping::archive::{DataKind, EntityType, FileEntry, ZipArchiveWriter};
use mzpeak_prototyping::param::{MetadataColumn, PRECURSOR_ORDINAL_COLUMN, PRECURSOR_ORDINAL_NAME, is_precursor_ordinal_mapping};
use mzpeak_prototyping::reader::visitor::AnyCURIEArray;
use mzpeak_prototyping::writer::{RowGroupCutter, row_group_max_bytes, unbounded_rows, write_row_groups};

/// Effective filter settings for one `.mzpeak → .mzpeak` run. Built by `main.rs` from the CLI/config.
#[derive(Debug, Default, Clone)]
pub struct FilterOpts {
    /// Keep spectra whose `spectrum.time` ∈ [min, max]. Unit matches the stored `spectrum.time`.
    pub rt: Option<(f64, f64)>,
    /// Keep spectra whose ms_level is in this set. Empty = no MS-level filter.
    pub ms_levels: Vec<u8>,
    /// Drop archive members matching any of these globs (`*`/`?` wildcards, `*` spans `/`).
    pub drop_aux: Vec<String>,
    /// Inject optical images (verbatim) into an imaging archive, reusing the forward-path embed logic.
    pub images: Vec<PathBuf>,
    /// Inject an SDRF sample-metadata TSV (verbatim).
    pub sdrf: Option<PathBuf>,
    /// `--mzqc`: inject an mzQC file as `run.mzQC` ([`crate::mzqc`]). A signed input is refused.
    pub mzqc: Option<crate::mzqc::MzQc>,
    /// `--pixel-size`: an imaging archive whose grid states no pixel size gains the supplied one
    /// ([`apply_user_pixel_size`]).
    pub pixel_size: Option<crate::imaging::UserPixelSize>,
    /// `--keep-aux`: keep only the auxiliary (non-core) members matching one of these globs. A member
    /// matching a `--drop-aux` glob is dropped all the same ([`member_dropped`]).
    pub keep_aux: Vec<String>,
    /// `--add-file PATH[=NAME]`: files streamed into the archive verbatim as `other` members.
    pub add_files: Vec<AddFile>,
    /// `--mz`: keep only the points of each spectrum inside its MS level's m/z range ([`crate::mz_cut`]).
    pub mz: Option<crate::mz_cut::MzRanges>,
    /// The zstd level of the re-encoded facets: `--zstd-level` (or a config file's `zstd_level`),
    /// else the converter's default ([`crate::DEFAULT_ZSTD_LEVEL`]; `None` here means that default).
    pub zstd_level: Option<i32>,
}

/// The zstd level [`run`] re-encodes at, set once per run from [`FilterOpts::zstd_level`]. A
/// process-wide value because the re-encode sits deep under the member walk; one archive is
/// filtered per process.
static ZSTD_LEVEL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(crate::DEFAULT_ZSTD_LEVEL);

/// One `--add-file`: the file on disk and the member name it gets.
#[derive(Debug, Clone)]
pub struct AddFile {
    pub path: PathBuf,
    pub name: String,
}

/// Parse `--add-file PATH[=ARCHIVE_NAME]`. A value naming an existing file is a PATH whole (a path may
/// hold `=`); otherwise it is split at its last `=`. Without a name the member is the file's base
/// name, at the archive root. The name is checked by [`check_member_name`].
pub fn parse_add_file(arg: &str) -> Result<AddFile> {
    let (path, name) = if Path::new(arg).is_file() {
        (PathBuf::from(arg), None)
    } else if let Some((p, n)) = arg.rsplit_once('=') {
        (PathBuf::from(p), Some(n.to_string()))
    } else {
        (PathBuf::from(arg), None)
    };
    let meta = std::fs::metadata(&path).with_context(|| format!("--add-file {}: cannot read it", path.display()))?;
    if !meta.is_file() {
        bail!("--add-file {}: not a regular file", path.display());
    }
    let name = match name {
        Some(n) => n,
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("--add-file {}: the file name is not UTF-8; give the member name as PATH=NAME", path.display()))?
            .to_string(),
    };
    check_member_name(&name).with_context(|| format!("--add-file {arg}"))?;
    Ok(AddFile { path, name })
}

/// A member name a file may be written under, in the archive (`--add-file`) or below an extraction
/// directory (`--extract`): relative, `/`-separated, no empty, `.` or `..` segment, no backslash, no
/// drive prefix or control character. The spec (container.md) names members by UTF-8 paths relative
/// to the archive root, and the provenance spec refuses path traversal.
pub fn check_member_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("an empty member name");
    }
    if name.contains('\\') {
        bail!("member name {name:?} holds a backslash; members are named with `/`");
    }
    if name.starts_with('/') || name.as_bytes().get(1) == Some(&b':') {
        bail!("member name {name:?} is absolute; members are named relative to the archive root");
    }
    if name.chars().any(char::is_control) {
        bail!("member name {name:?} holds a control character");
    }
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            bail!("member name {name:?} has an empty, `.` or `..` segment");
        }
        if part.contains(':') {
            bail!("member name {name:?} holds a `:` (a drive or a Windows alternate data stream)");
        }
        // Windows device names, with or without an extension, in any letter case.
        let stem = part.split('.').next().unwrap_or(part).trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && matches!(stem.as_bytes()[3], b'1'..=b'9'));
        if device {
            bail!("member name {name:?} names a Windows device ({part})");
        }
    }
    Ok(())
}

/// Names `--add-file` may not take: the index, and every name the spec gives a facet or the
/// provenance table — a suffix a reader classifies members by ([`MzPeakArchiveType::classify_from_suffix`]).
fn reserved_member_name(name: &str) -> Option<&'static str> {
    use mzpeak_prototyping::archive::MzPeakArchiveType;
    if name.eq_ignore_ascii_case("mzpeak_index.json") {
        return Some("the archive index");
    }
    match MzPeakArchiveType::classify_from_suffix(name) {
        MzPeakArchiveType::Other | MzPeakArchiveType::Proprietary => None,
        MzPeakArchiveType::ProvenanceSignature => Some("the name of the provenance (signature) table"),
        _ => Some("a name the spec gives a core facet (readers classify members by it)"),
    }
}

/// Is `name` dropped by `--drop-aux` / `--keep-aux`? `--drop-aux` names what goes; `--keep-aux` names
/// what of the auxiliary members stays. A member both name is dropped: `--drop-aux` is the later,
/// narrower word. A core member (`core`) is never dropped by `--keep-aux` (`--drop-aux` naming one is
/// refused in [`run`]), and the index is regenerated, never dropped.
fn member_dropped(opts: &FilterOpts, core: &HashSet<String>, name: &str) -> bool {
    if name == "mzpeak_index.json" {
        return false;
    }
    if opts.drop_aux.iter().any(|glob| glob_match(glob, name)) {
        return true;
    }
    !opts.keep_aux.is_empty() && !core.contains(name) && !opts.keep_aux.iter().any(|glob| glob_match(glob, name))
}

/// Parse an `--rt MIN-MAX` argument. Either bound may be omitted for an open range (`10-`, `-30`).
pub fn parse_rt(s: &str) -> Result<(f64, f64)> {
    let (a, b) = s
        .split_once('-')
        .ok_or_else(|| anyhow!("--rt expects MIN-MAX (e.g. 10-30); got {s:?}"))?;
    let lo = if a.trim().is_empty() {
        f64::NEG_INFINITY
    } else {
        a.trim().parse().with_context(|| format!("parsing --rt lower bound {a:?}"))?
    };
    let hi = if b.trim().is_empty() {
        f64::INFINITY
    } else {
        b.trim().parse().with_context(|| format!("parsing --rt upper bound {b:?}"))?
    };
    if lo > hi {
        bail!("--rt lower bound {lo} exceeds upper bound {hi}");
    }
    Ok((lo, hi))
}

/// Recognize mzPeak archives by the .mzpeak extension or their root index member.
pub fn is_mzpeak_input(input: &Path) -> bool {
    if input.is_dir() {
        return input.join("mzpeak_index.json").is_file();
    }
    if !input.is_file() {
        return false;
    }
    if input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mzpeak"))
    {
        return true;
    }
    // Cheap ZIP probe: does it contain the index member?
    let Ok(f) = File::open(input) else { return false };
    let Ok(mut zip) = zip::ZipArchive::new(BufReader::new(f)) else {
        return false;
    };
    zip.by_name("mzpeak_index.json").is_ok()
}

/// Inspection report for a mzPeak input: member list + spectrum / chromatogram counts. Used on the
/// no-`--output` path (and `-v`) in place of the mzdata-reader report, which cannot open a `.mzpeak`.
pub fn report_inspect(input: &Path) -> Result<()> {
    let (mut archive, index) = RewriteInput::open(input)?;
    let files = index_file_entries(&index)?;
    println!("input:         {}", input.display());
    println!("format:        mzPeak archive");
    let names = archive.names(&files);
    println!("members:       {}", names.len());
    for n in &names {
        println!("  - {n}");
    }
    let other = crate::mzqc::describe_other_members(&index);
    if !other.is_empty() {
        println!("other members: {}", other.len());
        for line in &other {
            println!("  - {line}");
        }
    }
    if let Some(entry) = find_member(&files, EntityType::Spectrum, DataKind::Metadata) {
        let bytes = archive.read(&entry.name)?;
        println!("spectra:       {}", parquet_row_count(&bytes)?);
    }
    if let Some(entry) = find_member(&files, EntityType::Chromatogram, DataKind::Metadata) {
        let bytes = archive.read(&entry.name)?;
        let rows = parquet_row_count(&bytes)?;
        // The one row an older converter wrote for a run without a chromatogram is a placeholder, not one.
        if rows == 1 && single_row_is_placeholder(&bytes).unwrap_or(false) {
            println!("chromatograms: 0 (one placeholder row: the run has no chromatogram)");
        } else {
            println!("chromatograms: {rows}");
        }
    } else {
        // Since 2026-12-04 a run without a chromatogram has no chromatogram facet at all.
        println!("chromatograms: 0 (no chromatogram facet)");
    }
    Ok(())
}

/// Whether the one row of a `chromatograms_metadata` facet is the placeholder of a run without a
/// chromatogram: an empty id (the row carries the `placeholder chromatogram` parameter too, since
/// 0.17.0; the empty id is what the manual tells a reader to skip on, and what older archives have).
fn single_row_is_placeholder(bytes: &[u8]) -> Result<bool> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?.build()?;
    for batch in reader {
        let batch = batch?;
        let Some(view) = facet_view(&batch, "chromatogram") else { return Ok(false) };
        let Some(ids) = view.column_by_name("id") else { return Ok(false) };
        let empty = ids
            .as_any()
            .downcast_ref::<arrow::array::LargeStringArray>()
            .map(|a| a.len() == 1 && a.is_valid(0) && a.value(0).is_empty())
            .or_else(|| ids.as_any().downcast_ref::<arrow::array::StringArray>().map(|a| a.len() == 1 && a.is_valid(0) && a.value(0).is_empty()));
        return Ok(empty.unwrap_or(false));
    }
    Ok(false)
}

/// Filter `input` (a `.mzpeak`) into `output` (a new `.mzpeak`) per `opts`.
pub fn run(input: &Path, output: &Path, opts: &FilterOpts) -> Result<()> {
    let level = opts.zstd_level.unwrap_or(crate::DEFAULT_ZSTD_LEVEL);
    ZstdLevel::try_new(level).map_err(|e| anyhow!("invalid zstd level {level}: {e}"))?;
    ZSTD_LEVEL.store(level, std::sync::atomic::Ordering::Relaxed);
    let (mut archive, mut index) = RewriteInput::open(input)?;
    crate::reject_legacy_tof_delta(input, index.pointer("/metadata/ims_calibration"))?;
    normalize_archive_contacts(&mut index)?;
    validate_grid_json(&index)?;
    let mut grid_migrated = migrate_grid_json(&mut index);
    let allow_legacy_scale = historical_scale_writer(&index);
    let mut scale_repaired = false;
    // `--pixel-size` on the archive's own grid, before anything is re-encoded: a contradiction with
    // a stated size is refused here.
    if let Some(user) = &opts.pixel_size {
        apply_user_pixel_size(&mut index, user, input)?;
    }
    let mut orig_files = index_file_entries(&index)?;
    // Core members (`is_core_facet`), which `--keep-aux` never drops: decided before the manifest is
    // amended below.
    let core: HashSet<String> = orig_files.values().filter(|fe| is_core_facet(fe)).map(|fe| fe.name.clone()).collect();
    let dropped_by_request = |name: &str| member_dropped(opts, &core, name);
    // `--mzqc` adds a member: not to a signed archive, and not over an mzQC it already holds unless
    // that one is dropped on purpose.
    if opts.mzqc.is_some() {
        crate::mzqc::refuse_signed(input, orig_files.values())?;
        if let Some(entry) = crate::mzqc::find_entry(&index).and_then(|e| e["name"].as_str()).filter(|name| !dropped_by_request(name)) {
            bail!(
                "{} already holds an mzQC ({entry}); to replace it, drop it in the same run: --drop-aux {entry}",
                input.display()
            );
        }
    }

    let member_names = archive.names(&orig_files);
    let present: HashSet<&String> = member_names.iter().collect();
    for name in orig_files.keys() {
        if !present.contains(name) {
            bail!("manifest member {name:?} is missing");
        }
    }


    // A drop glob must not take a core facet (`is_core_facet`) with it. Globs match every member, so
    // `*.parquet`, or naming `spectra_peaks.parquet` or a precursor sub-facet, wrote an unreadable
    // archive and exited 0. Checked before anything is written.
    for name in member_names.iter().filter(|n| opts.drop_aux.iter().any(|g| glob_match(g, n))) {
        if let Some(fe) = orig_files.get(name).filter(|fe| is_core_facet(fe)) {
            bail!(
                "--drop-aux would remove {name}, a core {:?} {:?} facet the archive cannot be read \
                 without; narrow the glob to auxiliary members",
                fe.entity_type,
                fe.data_kind
            );
        }
    }
    for glob in &opts.keep_aux {
        if !member_names.iter().any(|n| !core.contains(n) && glob_match(glob, n)) {
            log::warn!("--keep-aux {glob:?} matches no auxiliary member of {}", input.display());
        }
    }
    if !opts.keep_aux.is_empty() {
        let gone: Vec<&String> = member_names.iter().filter(|n| dropped_by_request(n)).collect();
        if !gone.is_empty() {
            log::info!("--keep-aux / --drop-aux leave out {} member(s)", gone.len());
        }
    }
    check_add_files(input, opts, &orig_files, &member_names, &dropped_by_request)?;

    // ── --mz: which spectra take which range ────────────────────────────────────────────────────
    let spectrum_meta = find_member(&orig_files, EntityType::Spectrum, DataKind::Metadata).map(|e| e.name.clone());
    let mz_levels: HashMap<u64, u8> = match (&opts.mz, &spectrum_meta) {
        (Some(_), None) => bail!("--mz: {} has no spectrum metadata facet", input.display()),
        (Some(_), Some(meta)) => {
            let bytes = archive.read(meta)?;
            let facet = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?;
            if facet.schema().column_with_name("spectrum").is_some() {
                bail!("{} uses the pre-0.7.0 packed metadata layout; reconvert the source before filtering by m/z", input.display());
            }
            crate::mz_cut::levels_of(facet.build()?.map(|b| b.map_err(anyhow::Error::from)))?
        }
        _ => HashMap::new(),
    };

    // ── survivors ───────────────────────────────────────────────────────────────────────────────
    // Read spectra_metadata once: compute the surviving spectrum-index set + the dangling-precursor
    // count. Metadata is one row per spectrum, so it is small relative to the peak facets.
    let filtering_spectra = opts.rt.is_some() || !opts.ms_levels.is_empty();
    let mut survivors = Survivors::default();
    if filtering_spectra {
        if let Some(entry) = find_member(&orig_files, EntityType::Spectrum, DataKind::Metadata) {
            let bytes = archive.read(&entry.name)?;
            let facet = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?;
            if facet.schema().column_with_name("spectrum").is_some() {
                bail!("{} uses the pre-0.7.0 packed metadata layout; reconvert the source before filtering by RT or MS level", input.display());
            }
            survivors = compute_survivors(facet, opts).context("computing surviving spectra")?;
        }
    }
    if filtering_spectra {
        log::info!("filter: keeping {}/{} spectra", survivors.kept.len(), survivors.total);
        if survivors.dangling > 0 {
            log::warn!("{} fragment spectra now reference a filtered-out precursor", survivors.dangling);
        }
    }
    // A spectrum filter keeps the survivors' rows and renumbers them; without one (`--drop-aux`,
    // `--sdrf`, `--image`) the spectrum facets are copied as they are.
    let spectra = filtering_spectra.then_some(&survivors);
    // Wavelength (UV/PDA) spectra take the rules of the mzML export (`exported_wavelength_spectra` in
    // main.rs), so filtering into an archive and exporting that writes the spectra a filtered export
    // does: `--ms-level` leaves them all out, since they have no MS level, and `--rt` keeps those inside
    // the window. `None` copies their facets as they are.
    let wavelength_meta = find_member(&orig_files, EntityType::WavelengthSpectrum, DataKind::Metadata)
        .filter(|file| !dropped_by_request(&file.name));
    let has_wavelength = wavelength_meta.is_some();
    let wavelength_rows = if let Some(entry) = wavelength_meta.filter(|_| filtering_spectra) {
        let bytes = archive.read(&entry.name)?;
        Some(index_times(ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?, &entry.name)?)
    } else {
        None
    };
    // The kept wavelength spectra, renumbered 0..n-1 as the mass spectra are.
    let wavelength_survivors: Option<Renumber> = if !has_wavelength || !filtering_spectra {
        None
    } else if !opts.ms_levels.is_empty() {
        log::warn!(
            "--ms-level leaves out the {} wavelength (UV/PDA) spectra, which have no MS level",
            wavelength_rows.as_ref().map_or(0, Vec::len)
        );
        Some(Renumber::default())
    } else if let (Some(rows), Some((lo, hi))) = (&wavelength_rows, opts.rt) {
        let kept = Renumber::new(rows.iter().filter(|(_, t)| t.is_some_and(|t| t >= lo && t <= hi)).map(|(i, _)| *i));
        log::info!("filter: keeping {}/{} wavelength spectra", kept.len(), rows.len());
        Some(kept)
    } else {
        log::warn!("--rt: wavelength spectra have no metadata times to filter by; their facets are copied as they are");
        None
    };

    // ── chromatogram truncation prepass ─────────────────────────────────────────────────────────
    // Under --rt, learn which of each chromatogram's points survive, so chromatograms_metadata can
    // follow the truncation: its number_of_data_points, and its auxiliary arrays (the value arrays
    // with no data-facet column, one value per point).
    let chrom_kept = match (opts.rt, find_member(&orig_files, EntityType::Chromatogram, DataKind::DataArray)) {
        (Some(rt), Some(entry)) => chromatogram_kept_points(&archive.read(&entry.name)?, rt)?,
        _ => None,
    };

    let mut imaging_removed = false;
    if index.pointer("/metadata/imaging").is_some_and(crate::imaging::is_marked) {
        let scans = find_member(&orig_files, EntityType::Spectrum, DataKind::Scans);
        let positioned = match scans {
            Some(entry) => has_positioned_scan(&archive.read(&entry.name)?, spectra.map(|s| &s.kept))?,
            None => false,
        };
        if !positioned {
            log::info!("removing the Imaging marker because the output contains no positioned scans");
            index["metadata"].as_object_mut().unwrap().remove("imaging");
            imaging_removed = true;
        }
    }

    let omit_wavelength = wavelength_survivors.as_ref().is_some_and(Renumber::is_empty);
    let default_processing = index.pointer("/metadata/run/default_data_processing_id").and_then(|id| id.as_str());
    let mut repairs = HashMap::new();
    for (name, file) in &orig_files {
        if !dropped_by_request(name) && known_parquet(file) && !(omit_wavelength && file.entity_type == EntityType::WavelengthSpectrum) {
            let repair = archive.inspect_parquet(input, file, allow_legacy_scale, default_processing).with_context(|| format!("checking facet {name}"))?;
            grid_migrated |= repair.migrate_grid;
            repairs.insert(name.clone(), repair);
        }
    }

    if let Some(survivors) = spectra.filter(|s| s.kept.len() != s.total) {
        if let (Some(precursors), Some(ions)) = (
            find_member(&orig_files, EntityType::Spectrum, DataKind::Precursors),
            find_member(&orig_files, EntityType::Spectrum, DataKind::SelectedIons),
        ) {
            let precursor_bytes = archive.read(&precursors.name)?;
            let name = ions.name.clone();
            if let Some(plan) = IonOwnershipRepair::plan(
                &precursor_bytes, &archive.read(&name)?, &survivors.kept, &ions.column_mapping,
            )? {
                let owner_column = plan.column.clone();
                repairs.get_mut(&name).expect("core selected-ion facet has an inspection").ion_ownership = Some(plan);
                let entry = orig_files.get_mut(&name).expect("selected-ion facet is in manifest");
                if !entry.column_mapping.iter().any(|column| {
                    is_precursor_ordinal_mapping(column) && column.path == [owner_column.as_str()]
                }) {
                    let mapping = MetadataColumn::new(
                        PRECURSOR_ORDINAL_NAME.to_owned(), vec![owner_column], None,
                    );
                    let raw = index["files"].as_array_mut().unwrap().iter_mut()
                        .find(|file| file["name"] == name).unwrap();
                    let columns = &mut raw["column_mapping"];
                    if columns.is_null() {
                        *columns = serde_json::json!([]);
                    }
                    columns.as_array_mut().expect("manifest column_mapping was parsed")
                        .push(serde_json::to_value(&mapping)?);
                    entry.column_mapping.push(mapping);
                }
            }
        }
    }

    // ── --mz: the two spectrum signal facets first ──────────────────────────────────────────────
    // Their outcome per spectrum (points kept, TIC, base peak, m/z range) is what spectra_metadata is
    // refreshed from, in whatever order the archive stores its members. Held until the member loop
    // writes them in their place.
    let mut precut: HashMap<String, (Vec<u8>, bool)> = HashMap::new();
    let (mut mz_data, mut mz_peaks): (Option<crate::mz_cut::FacetPlan>, Option<crate::mz_cut::FacetPlan>) = (None, None);
    if let Some(ranges) = &opts.mz {
        // The facets, their layout and the spectra with rows in them.
        let mut facets = Vec::new();
        for kind in [DataKind::DataArray, DataKind::Peaks] {
            let Some(entry) = find_member(&orig_files, EntityType::Spectrum, kind.clone()).cloned() else {
                facets.push(None);
                continue;
            };
            let bytes = archive.read(&entry.name)?;
            let class = classify_facet(&bytes, &entry).with_context(|| format!("classifying facet {}", entry.name))?;
            let Facet::SpectrumData(field) = class.clone() else {
                bail!("--mz: {} is not laid out as a spectrum signal facet (no struct with a spectrum_index)", entry.name);
            };
            let present = signal_spectra(&bytes, &field).with_context(|| format!("reading the spectrum indices of {}", entry.name))?;
            let info = crate::mz_cut::FacetInput { present, point: field == "point" };
            facets.push(Some((entry, bytes, class, field, info)));
        }
        // Which points stay, decided on the m/z the reader returns, for the spectra the run keeps.
        let keep = |i: u64| spectra.is_none_or(|s| s.kept.contains(i));
        let info = |k: usize| facets[k].as_ref().map(|f| &f.4);
        let (data_plan, peaks_plan) = crate::mz_cut::plan(input, ranges, &mz_levels, &keep, info(0), info(1))
            .context("--mz: reading the spectra")?;
        for (facet, mut plan) in facets.into_iter().zip([data_plan, peaks_plan]) {
            let (Some((entry, bytes, class, field, _)), Some(plan_ref)) = (facet, plan.as_mut()) else { continue };
            let name = entry.name.clone();
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?;
            let cutter = crate::mz_cut::Cutter::new(builder.metadata(), builder.schema(), &field, plan_ref, &name)?;
            drop(builder);
            let mut repair = repairs.remove(&name).unwrap_or_default();
            if grid_migrated {
                repair.migrate_grid = true;
            }
            let any = plan_ref.any();
            let out = if any || filtering_spectra || repair.needed() {
                Some(process_parquet(&name, &bytes, class, spectra, opts, chrom_kept.as_ref(),
                    wavelength_survivors.as_ref(), &repair, any.then_some(MzStep::Cut(&cutter)))
                    .with_context(|| format!("cutting facet {name} to the --mz range"))?)
            } else {
                None
            };
            scale_repaired |= repair.scale_applied.get();
            let outcome = cutter.finish().with_context(|| format!("cutting facet {name} to the --mz range"))?;
            crate::mz_cut::absorb(plan_ref, &outcome);
            log::info!("--mz: {name}: {} spectra cut, {} points removed", plan_ref.spectra_changed(), plan_ref.points_removed());
            if plan_ref.numpress_reencoded > 0 {
                log::warn!(
                    "--mz: {name}: {} numpress-linear chunks could not keep their fixed point and were compressed again \
                     within the source chunks' error bound; their m/z moved by at most {:e} (the filter block's \
                     `numpress_max_abs_mz_change`)",
                    plan_ref.numpress_reencoded, plan_ref.numpress_max_error
                );
            }
            // Nothing cut and nothing else to change: the member is copied byte for byte.
            precut.insert(name, match out {
                Some(out) => (out, true),
                None => (bytes, false),
            });
            if entry.data_kind == DataKind::DataArray { mz_data = plan } else { mz_peaks = plan }
        }
    }
    let mz_changed = mz_data.iter().chain(&mz_peaks).any(crate::mz_cut::FacetPlan::any);
    let mz_refresh = mz_changed.then(|| MzStep::Refresh(mz_data.as_ref(), mz_peaks.as_ref()));
    // The TIC and base-peak chromatograms this converter summed over the spectra follow the cut.
    let summed = if mz_changed {
        summed_chromatograms(&mut archive, &orig_files, mz_data.as_ref(), mz_peaks.as_ref())
            .context("--mz: recomputing the summed TIC and base-peak chromatograms")?
    } else {
        SummedChromatograms::default()
    };
    let chrom_data_name = find_member(&orig_files, EntityType::Chromatogram, DataKind::DataArray).map(|e| e.name.clone());
    let summed_step = (!summed.values.is_empty()).then(|| MzStep::Summed(&summed.values));
    if !summed.ids.is_empty() {
        log::info!("--mz: the summed chromatograms {} are recomputed from the m/z-filtered spectra", summed.ids.join(", "));
    }

    // ── write the output archive ────────────────────────────────────────────────────────────────
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    // Same atomic-output discipline as the convert lanes: the archive is assembled under
    // `<out>.mzpeak.tmp` and renamed into place at the end, so a failure mid-copy cannot leave a
    // partial archive under the output name — and under `--force` cannot have already destroyed
    // the previous one. The guard is declared before the handle so the file closes before it is
    // removed (Windows cannot unlink an open file).
    let tmp = output.with_extension("mzpeak.tmp");
    let tmp_guard = crate::TmpGuard::new(&tmp);
    let out = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let mut w = ZipArchiveWriter::new(out);

    let mut dropped: Vec<String> = Vec::new();
    let mut changed_members = HashSet::from(["mzpeak_index.json".to_owned()]);
    let mut signature_members = Vec::new();

    for name in &member_names {
        if name == "mzpeak_index.json" {
            continue; // regenerated at finish()
        }
        if dropped_by_request(name) {
            changed_members.insert(name.clone());
            dropped.push(name.clone());
            continue;
        }
        let fe = orig_files
            .get(name)
            .cloned()
            .unwrap_or_else(|| synthesize_entry(name));
        if fe.entity_type == EntityType::Provenance && fe.data_kind == DataKind::Signature {
            signature_members.push(fe);
            continue;
        }
        let known_table = known_parquet(&fe);
        if known_table && fe.entity_type == EntityType::WavelengthSpectrum && omit_wavelength {
            changed_members.insert(name.clone());
            continue;
        }
        if let Some((out_bytes, rewritten)) = precut.remove(name) {
            // A signal facet `--mz` cut above.
            let out_bytes = bytes::Bytes::from(out_bytes);
            if rewritten {
                changed_members.insert(name.clone());
            }
            w.note_cv_usage(parquet_cv_usage(out_bytes.clone(), &fe)?);
            w.add_file_from_read(&mut std::io::Cursor::new(&out_bytes), None::<&String>, Some(fe))
                .with_context(|| format!("writing member {name}"))?;
            continue;
        }
        let mz_here = mz_refresh
            .filter(|_| spectrum_meta.as_deref() == Some(name.as_str()))
            .or(summed_step.filter(|_| chrom_data_name.as_deref() == Some(name.as_str())));
        let possible_table = spectra.is_some() && matches!(fe.entity_type, EntityType::Spectrum)
            && (matches!(&fe.data_kind, DataKind::Other(kind) if kind != "other")
                || (fe.data_kind == DataKind::Proprietary
                    && matches!(name.as_str(), "vendor_scan_trailers.parquet" | "vendor_scan_trailers_wide.parquet")));
        let mut repair = repairs.remove(name).unwrap_or_default();
        if known_table && grid_migrated {
            repair.migrate_grid = true;
        }
        let mut src = archive.open_member(name)?;
        let mut prefix = Vec::new();
        if possible_table {
            src.by_ref().take(4).read_to_end(&mut prefix)?;
        }
        let parquet = known_table || prefix == b"PAR1";
        let mut src = std::io::Cursor::new(prefix).chain(src);
        if let (true, Some(window)) = (name == crate::device_traces::MEMBER, opts.rt) {
            // The untyped device traces beside the chromatograms are cut to the window like them.
            let mut bytes = Vec::new();
            src.read_to_end(&mut bytes)?;
            let out_bytes = crate::device_traces::cut(&bytes, window).with_context(|| format!("rewriting {name}"))?;
            if out_bytes != bytes {
                changed_members.insert(name.clone());
            }
            w.add_file_from_read(&mut std::io::Cursor::new(&out_bytes), None::<&String>, Some(fe))
                .with_context(|| format!("writing member {name}"))?;
            continue;
        }
        if parquet && (filtering_spectra || chrom_kept.is_some() || repair.needed() || mz_here.is_some()) {
            let mut bytes = Vec::new();
            src.read_to_end(&mut bytes)?;
            let out_bytes = if filtering_spectra || chrom_kept.is_some() || mz_here.is_some() {
                let class = classify_facet(&bytes, &fe)
                    .with_context(|| format!("classifying facet {name}"))?;
                process_parquet(name, &bytes, class, spectra, opts, chrom_kept.as_ref(),
                    wavelength_survivors.as_ref(), &repair, mz_here)
            } else {
                repair.copy_or_repair(&bytes)
            }.with_context(|| format!("rewriting facet {name}"))?;
            scale_repaired |= repair.scale_applied.get();
            // Through the hashing path: the bytes changed, so the SHA-512 must be recomputed. The
            // entry is the source's, and `start_for_entry` + `write_all` shipped its old checksum on
            // the re-encoded bytes (review 2026-09-30).
            if out_bytes != bytes {
                changed_members.insert(name.clone());
            }
            let out_bytes = bytes::Bytes::from(out_bytes);
            if known_table {
                w.note_cv_usage(parquet_cv_usage(out_bytes.clone(), &fe)?);
            }
            w.add_file_from_read(&mut std::io::Cursor::new(&out_bytes), None::<&String>, Some(fe))
                .with_context(|| format!("writing member {name}"))?;
        } else {
            w.note_cv_usage(repair.source_cv_usage);
            // Unchanged members are copied verbatim.
            w.add_file_from_read(&mut src, None::<&String>, Some(fe))
                .with_context(|| format!("copying member {name}"))?;
        }
    }

    // ── index metadata: carry the originals, add filter provenance ──────────────────────────────
    // Before the injection: an image is placed on the source's `metadata.imaging` grid and joins
    // that marker, and an injected SDRF's back-references replace the source's. Carried after it,
    // the marker was missing when the image needed its grid (every --image refused) and would have
    // overwritten the embed's blocks.
    let mut injected: Vec<String> = Vec::new();
    for img in &opts.images {
        injected.push(img.file_name().and_then(|n| n.to_str()).unwrap_or("image").to_string());
    }
    if opts.sdrf.is_some() {
        injected.push("sample_metadata/sdrf.tsv".to_string());
    }
    if opts.sdrf.is_some() {
        changed_members.insert("sample_metadata/sdrf.tsv".to_owned());
    }
    if opts.mzqc.is_some() {
        injected.push(crate::mzqc::MEMBER.to_string());
        changed_members.insert(crate::mzqc::MEMBER.to_owned());
    }
    for add in &opts.add_files {
        injected.push(add.name.clone());
        changed_members.insert(add.name.clone());
    }
    let source_members: HashSet<_> = member_names.iter().map(String::as_str).collect();
    let mut proofs = Vec::new();
    for entry in signature_members {
        let bytes = archive.read(&entry.name)?;
        match signature_targets(&bytes, &source_members) {
            Ok(targets) => proofs.push((entry, bytes, targets)),
            Err(error) => {
                log::warn!("Omitting {} because its signed scope could not be read: {error}", entry.name);
                changed_members.insert(entry.name.clone());
                dropped.push(entry.name);
            }
        }
    }
    // Any omitted proof is itself a changed member. Propagate until no remaining proof covers it.
    loop {
        let count = proofs.len();
        proofs.retain(|(entry, _, targets)| {
            let Some(member) = targets.iter().find(|name| changed_members.contains(*name)) else {
                return true;
            };
            log::warn!("Omitting {} because signed member {member} changed", entry.name);
            changed_members.insert(entry.name.clone());
            dropped.push(entry.name.clone());
            false
        });
        if proofs.len() == count {
            break;
        }
    }
    for (entry, bytes, _) in proofs {
        w.add_file_from_read(&mut std::io::Cursor::new(bytes), None::<&String>, Some(entry))
            .context("copying provenance member")?;
    }
    // The entities whose kept indices moved: a filter that keeps a leading run (an `--rt` window from
    // the first spectrum) renumbers nothing, and says so.
    let mut renumbered: Vec<&str> = Vec::new();
    if spectra.is_some_and(|s| !s.kept.is_identity()) {
        renumbered.push("spectrum");
    }
    if wavelength_survivors.as_ref().is_some_and(|w| !w.is_identity()) {
        renumbered.push("wavelength_spectrum");
    }
    if grid_migrated {
        declare_grid_upgrade(&mut index)?;
    }
    let mz_outcome = MzOutcome { data: mz_data.as_ref(), peaks: mz_peaks.as_ref(), changed: mz_changed, summed: &summed };
    if mz_changed {
        // An mzQC carried from the source measured the spectra before the cut.
        if let Some(qc) = crate::mzqc::find_entry(&index).and_then(|e| e["name"].as_str()).filter(|n| !dropped.iter().any(|d| d == n)) {
            log::warn!(
                "--mz: the embedded mzQC {qc} describes the spectra before the m/z filter; its metrics no longer \
                 match this archive (drop it with --drop-aux {qc}, or replace it with --mzqc)"
            );
        }
        if !summed.kept.is_empty() {
            log::warn!(
                "--mz: the TIC or base-peak chromatogram(s) {} are not sums this converter made over these spectra \
                 and are copied unchanged; they no longer match the m/z-filtered spectra (the index's `filter.mz` \
                 block says so)",
                summed.kept.join(", ")
            );
        }
    }
    carry_index_metadata(&mut w, &index, opts, input, &dropped, &injected, spectra, &renumbered, imaging_removed, scale_repaired, &mz_outcome)?;

    // ── injection (Phase 1) ─────────────────────────────────────────────────────────────────────
    // Reuse the forward-path verbatim embed. --image needs the carried marker's pixel grid, so it
    // is refused on an archive that is not imaging; --sdrf needs no grid.
    if !opts.images.is_empty() || opts.sdrf.is_some() {
        crate::embed_aux::embed_into_archive(&mut w, input, &opts.images, opts.sdrf.as_deref())
            .context("injecting aux members")?;
    }
    if let Some(qc) = &opts.mzqc {
        crate::mzqc::embed(&mut w, qc)?;
    }
    // `--add-file`: streamed from disk (never held whole), stored, SHA-512 taken on the way.
    for add in &opts.add_files {
        let entry = FileEntry::new(add.name.clone(), EntityType::Other("other".into()), DataKind::Other("other".into()));
        let mut file = BufReader::new(File::open(&add.path).with_context(|| format!("--add-file {}", add.path.display()))?);
        w.add_file_from_read(&mut file, None::<&String>, Some(entry))
            .with_context(|| format!("adding {} as {}", add.path.display(), add.name))?;
        log::info!("added {} as {}", add.path.display(), add.name);
    }

    if let Some(entries) = index["files"].as_array_mut() {
        entries.retain(|entry| !entry["name"].as_str().is_some_and(|name| dropped.iter().any(|d| d == name)));
        // After the retain: a dropped `run.mzQC` of the source has this name too.
        if opts.mzqc.is_some() {
            entries.push(crate::mzqc::index_entry());
        }
        for add in &opts.add_files {
            entries.push(add_file_index_entry(&add.name));
        }
    }
    w.finish_preserving_index(index).with_context(|| format!("finalizing {}", output.display()))?;
    tmp_guard.finish(output)?;
    Ok(())
}

/// The spectrum indices with rows in a signal facet (its `<field>.spectrum_index`).
fn signal_spectra(bytes: &[u8], field: &str) -> Result<BTreeSet<u64>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    let mask = ProjectionMask::columns(builder.parquet_schema(), [format!("{field}.spectrum_index").as_str()]);
    let mut out = BTreeSet::new();
    for batch in builder.with_projection(mask).build()? {
        let batch = batch?;
        let s = struct_col(&batch, field).ok_or_else(|| anyhow!("expected `{field}` struct column"))?;
        let idx = s.column_by_name("spectrum_index").and_then(to_u64).ok_or_else(|| anyhow!("no integer {field}.spectrum_index"))?;
        out.extend(idx.iter().flatten());
    }
    Ok(out)
}

/// The index entry of an `--add-file` member, without the checksum (`finish_preserving_index` fills
/// it in from the bytes written): entity type and data kind `other`, no parameters — a member whose
/// format no PSI-MS term this tool sets names (an image, a PDF, a table).
fn add_file_index_entry(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "entity_type": "other",
        "data_kind": "other",
        "column_mapping": [],
        "parameters": [],
    })
}

/// What `--mz` did, for the index ([`carry_index_metadata`]).
struct MzOutcome<'a> {
    data: Option<&'a crate::mz_cut::FacetPlan>,
    peaks: Option<&'a crate::mz_cut::FacetPlan>,
    /// A point was removed from some spectrum.
    changed: bool,
    /// The summed chromatograms recomputed, and the TIC / base-peak ones copied unchanged.
    summed: &'a SummedChromatograms,
}

/// Check the `--add-file` members before anything is written: not into a signed archive (a member no
/// signature covers, and this tool does not sign), no name the spec reserves, and no name another
/// member holds — one of the source's that stays (one dropped in the same run frees its name), an
/// `--sdrf` / `--mzqc` / `--image` member, or another `--add-file`. A file a dedicated option embeds
/// with its own index entry is pointed there.
fn check_add_files(
    input: &Path,
    opts: &FilterOpts,
    files: &HashMap<String, FileEntry>,
    members: &[String],
    dropped: &dyn Fn(&str) -> bool,
) -> Result<()> {
    if opts.add_files.is_empty() {
        return Ok(());
    }
    if let Some(sig) = files.values().find(|e| e.entity_type == EntityType::Provenance && e.data_kind == DataKind::Signature) {
        bail!(
            "{} is signed (provenance member {}): --add-file would leave a member no signature covers, and this \
             tool does not sign. Nothing was written. Add the file before the archive is signed, or have the \
             signer add it and re-sign.",
            input.display(),
            sig.name
        );
    }
    let provenance: HashSet<&str> = files.values().filter(|e| e.entity_type == EntityType::Provenance).map(|e| e.name.as_str()).collect();
    let mut taken: HashMap<String, &'static str> = members.iter().filter(|m| !dropped(m)).map(|m| (m.clone(), "a member of the archive")).collect();
    if opts.sdrf.is_some() {
        taken.insert("sample_metadata/sdrf.tsv".into(), "the --sdrf member");
    }
    if opts.mzqc.is_some() {
        taken.insert(crate::mzqc::MEMBER.into(), "the --mzqc member");
    }
    for add in &opts.add_files {
        check_member_name(&add.name).with_context(|| format!("--add-file {}", add.path.display()))?;
        if let Some(why) = reserved_member_name(&add.name) {
            bail!("--add-file {}: {:?} is {why}; choose another name with PATH=NAME", add.path.display(), add.name);
        }
        if provenance.contains(add.name.as_str()) {
            bail!("--add-file {}: {:?} is the archive's provenance member", add.path.display(), add.name);
        }
        if !opts.images.is_empty() && add.name.starts_with("images/image_") {
            bail!("--add-file {}: {:?} is where --image embeds its images", add.path.display(), add.name);
        }
        if let Some(holder) = taken.get(&add.name) {
            bail!(
                "--add-file {}: {:?} is already {holder}; to replace a member of the archive, drop it in the same \
                 run (--drop-aux {}), or choose another name with PATH=NAME",
                add.path.display(), add.name, add.name
            );
        }
        taken.insert(add.name.clone(), "another --add-file member");
        let lower = add.name.to_ascii_lowercase();
        if lower.ends_with(".mzqc") {
            log::warn!(
                "--add-file {}: an mzQC file is embedded with its format term (MS:1003160) by --mzqc, which readers \
                 and --extract-mzqc find it by; --add-file stores it as an untyped `other` member",
                add.path.display()
            );
        } else if lower.contains("sdrf") && (lower.ends_with(".tsv") || lower.ends_with(".txt")) {
            log::warn!(
                "--add-file {}: an SDRF is embedded by --sdrf, with its `sdrf` data kind and the index's \
                 study / sample_metadata back-references; --add-file stores it as an untyped `other` member",
                add.path.display()
            );
        }
    }
    Ok(())
}

/// A glob row signs preceding signature rows. Their order and bytes stay intact if the table is copied.
fn signature_targets(bytes: &[u8], source_members: &HashSet<&str>) -> Result<BTreeSet<String>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    let filename_index = builder.schema().index_of("filename")?;
    let filename_type = builder.schema().field(filename_index).data_type();
    let filename_type = match filename_type {
        DataType::Dictionary(_, values) => values.as_ref(),
        data_type => data_type,
    };
    if !matches!(filename_type, DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View) {
        bail!("invalid provenance filename type {filename_type}");
    }
    let projection = ProjectionMask::roots(builder.parquet_schema(), [filename_index]);
    let mut targets = BTreeSet::new();
    for batch in builder.with_projection(projection).build()? {
        let batch = batch?;
        let names = arrow::compute::cast(batch.column(0), &DataType::LargeUtf8)?;
        let names = names.as_any().downcast_ref::<arrow::array::LargeStringArray>().unwrap();
        for name in names.iter() {
            let name = name.context("null provenance filename")?;
            if name == "*" {
                continue;
            }
            // In an unpacked archive the manifest enumerates candidate paths. The ordinary
            // member copy separately checks that each listed file exists and is readable.
            if !source_members.contains(name) {
                bail!("signed member {name} is absent from the input archive");
            }
            targets.insert(name.to_owned());
        }
    }
    Ok(targets)
}

/// Bring every contact to the spec's parameters-only form ([`crate::mzml_contact::normalize`]): an
/// archive written by 0.19.0 through 0.19.4 holds the name and affiliation in Draft 6's dedicated
/// fields, which the rewrite turns back into their params.
fn normalize_archive_contacts(index: &mut serde_json::Value) -> Result<()> {
    use serde_json::Value;
    let Some(contacts) = index.pointer_mut("/metadata/file_description/contacts").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for (i, contact) in contacts.iter_mut().enumerate() {
        crate::mzml_contact::normalize(contact, i)?;
    }
    Ok(())
}

/// A facet `--drop-aux` must not remove: any spectrum or chromatogram facet that is not proprietary.
/// The Thermo `vendor_*` facets `--no-vendor` drops are proprietary. A kind this build does not know
/// (`DataKind::Other`) is core, as `classify_facet` treats it as a secondary to filter rather than an
/// extra. Chromatogram facets are core too: dropping `chromatograms_data` under `--rt` wrote metadata
/// point counts refreshed from the facet that was dropped. The wavelength (UV/PDA) facets stay
/// droppable: they reference only each other, so `--drop-aux 'wavelength_spectra*'` strips the trace
/// and leaves a readable archive.
fn known_parquet(entry: &FileEntry) -> bool {
    !matches!(entry.entity_type, EntityType::Provenance | EntityType::Other(_))
        && !matches!(entry.data_kind, DataKind::Proprietary | DataKind::Other(_))
}

fn is_core_facet(fe: &FileEntry) -> bool {
    matches!(fe.entity_type, EntityType::Spectrum | EntityType::Chromatogram)
        && !matches!(fe.data_kind, DataKind::Proprietary)
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// Survivors + dangling precursors
// ══════════════════════════════════════════════════════════════════════════════════════════════

fn find_member(files: &HashMap<String, FileEntry>, entity: EntityType, kind: DataKind) -> Option<&FileEntry> {
    files.values().find(|entry| entry.entity_type == entity && entry.data_kind == kind)
}

fn spectrum_entity(wavelength: bool) -> EntityType {
    if wavelength { EntityType::WavelengthSpectrum } else { EntityType::Spectrum }
}

/// `(index, time)` of every row of an archive's spectrum metadata facet (`wavelength` false) or its
/// wavelength-spectrum one, in stored order, with `None` for a row that states no time. `None` when
/// the archive has no such facet. The 64-bit `time` column, not a reader's description, whose time
/// comes from the scans facet and is 0.0, a real time, where that facet has no row. Read through the
/// archive `reader` opened, whose index is not parsed a second time.
pub(crate) fn metadata_index_times(reader: &MzPeakReader, wavelength: bool) -> Result<Option<Vec<(u64, Option<f64>)>>> {
    let Some(entry) = reader.file_index().find_entry(&spectrum_entity(wavelength), &DataKind::Metadata) else {
        return Ok(None);
    };
    let facet = reader.open_parquet(&entry.name).with_context(|| format!("opening {}", entry.name))?;
    Ok(Some(index_times(facet, &entry.name)?))
}

/// `(index, time)` of every row of a metadata facet, in stored order ([`metadata_index_times`]).
fn index_times<T: ChunkReader + 'static>(facet: ParquetRecordBatchReaderBuilder<T>, member: &str) -> Result<Vec<(u64, Option<f64>)>> {
    let reader = facet.build().with_context(|| format!("reading {member}"))?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch?;
        let view = facet_view(&batch, "spectrum")
            .ok_or_else(|| anyhow!("{member} has neither a `spectrum` struct nor an `index` column"))?;
        let index = lossless(view.column_by_name("index"), DataType::is_integer, &DataType::UInt64)
            .ok_or_else(|| anyhow!("{member} has no unsigned integer `index` column"))?;
        let index = index.as_any().downcast_ref::<UInt64Array>().expect("cast to UInt64");
        let time = lossless(view.column_by_name("time"), DataType::is_floating, &DataType::Float64);
        let time = time.as_ref().and_then(|t| t.as_any().downcast_ref::<Float64Array>());
        for row in 0..batch.num_rows() {
            rows.push((index.value(row), time.filter(|t| t.is_valid(row)).map(|t| t.value(row))));
        }
    }
    Ok(rows)
}

/// The scans an archive stores WITHOUT an instrument configuration, for its mass spectra
/// (`wavelength` false) or its wavelength spectra: spectrum index → the positions of such scans
/// among that spectrum's scan rows, in stored order, which is the order the reader hands a
/// spectrum's scans over in. Empty for nearly every archive: the lanes store a null only for a
/// reference they dropped (`mzml:dangling-reference-dropped`).
///
/// The reader cannot tell: it skips a null and leaves the scan the number 0, the FIRST
/// configuration, so the export of such an archive wrote the scan under `IC1` where the direct
/// export of its source writes it under the run's default. Read from the scans facet itself (the
/// split layout's; the reader refuses the packed one of pre-0.7.0 archives): two columns, and a
/// second time only when one is null. A facet without the column states nothing, and stays as read.
pub(crate) fn scans_without_configuration(reader: &MzPeakReader, wavelength: bool) -> Result<HashMap<u64, Vec<usize>>> {
    let Some(entry) = reader.file_index().find_entry(&spectrum_entity(wavelength), &DataKind::Scans) else {
        return Ok(HashMap::new());
    };
    let member = &entry.name;
    // Each scan row as (spectrum index, whether its configuration is null), in stored order; a
    // batch without a null is not walked unless `all` asks for every row.
    let rows = |all: bool, visit: &mut dyn FnMut(u64, bool)| -> Result<()> {
        let facet = reader.open_parquet(member).with_context(|| format!("opening {member}"))?;
        let schema = facet.schema().clone();
        let column = ["instrument_configuration_id", "instrument_configuration_ref"].into_iter().find(|c| schema.column_with_name(c).is_some());
        let (Ok(source), Some(column)) = (schema.index_of("source_index"), column) else { return Ok(()) };
        let mask = ProjectionMask::roots(facet.parquet_schema(), [source, schema.index_of(column)?]);
        for batch in facet.with_projection(mask).build().with_context(|| format!("reading {member}"))? {
            let batch = batch?;
            let (Some(source), Some(configuration)) = (batch.column_by_name("source_index").and_then(to_u64), batch.column_by_name(column)) else {
                bail!("{member}: `source_index` is not an integer column");
            };
            if !all && configuration.null_count() == 0 {
                continue;
            }
            for row in (0..batch.num_rows()).filter(|&r| source.is_valid(r)) {
                visit(source.value(row), configuration.is_null(row));
            }
        }
        Ok(())
    };
    let mut without: HashMap<u64, Vec<usize>> = HashMap::new();
    rows(false, &mut |spectrum, null| {
        if null {
            without.entry(spectrum).or_default();
        }
    })?;
    if without.is_empty() {
        return Ok(without);
    }
    // The position of each such scan among its spectrum's rows: counted over every row of the
    // spectra that have one.
    let mut seen: HashMap<u64, usize> = HashMap::new();
    rows(true, &mut |spectrum, null| {
        if let Some(positions) = without.get_mut(&spectrum) {
            let at = seen.entry(spectrum).or_default();
            if null {
                positions.push(*at);
            }
            *at += 1;
        }
    })?;
    Ok(without)
}

/// The spectra `opts` keeps in the archive `reader` opened, from one scan of its spectrum metadata —
/// what [`run`] filters by, for the `.mzpeak` → mzML export. The export used to open the archive a
/// second time for this and parse its index again, every warning of that parse (one per vendor
/// member of a timsTOF archive) printed twice.
pub fn surviving_spectra(reader: &MzPeakReader, opts: &FilterOpts) -> Result<Survivors> {
    let Some(entry) = reader.file_index().find_entry(&EntityType::Spectrum, &DataKind::Metadata) else {
        return Ok(Survivors::default());
    };
    let facet = reader.open_parquet(&entry.name).with_context(|| format!("opening {}", entry.name))?;
    compute_survivors(facet, opts).context("computing surviving spectra")
}

/// Old and new numbering of the entities a filter keeps. `kept` holds the kept indices, ascending,
/// and a kept entity's new index is its position there: what the rewrite keeps is numbered 0..n-1 in
/// index order, as the spec's `index` (0-based, incrementing by 1 per entry) requires. The HUPO
/// reference reader sizes its spectrum iterator by the row count and looks each spectrum up by index,
/// so the sparse indices a rewrite used to keep raised a KeyError there.
#[derive(Debug, Clone, Default)]
pub struct Renumber {
    kept: Vec<u64>,
}

impl Renumber {
    /// From the kept indices, in any order.
    fn new(kept: impl IntoIterator<Item = u64>) -> Self {
        let mut kept: Vec<u64> = kept.into_iter().collect();
        kept.sort_unstable();
        kept.dedup();
        Self { kept }
    }

    /// The new index of the entity with old index `old`, `None` when it was not kept.
    fn get(&self, old: u64) -> Option<u64> {
        self.kept.binary_search(&old).ok().map(|at| at as u64)
    }

    pub fn contains(&self, old: u64) -> bool {
        self.kept.binary_search(&old).is_ok()
    }

    pub fn len(&self) -> usize {
        self.kept.len()
    }

    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }

    /// Nothing moves: the kept indices are already 0..n-1.
    fn is_identity(&self) -> bool {
        self.kept.last().is_none_or(|&last| last + 1 == self.kept.len() as u64)
    }
}

/// What a spectrum filter keeps, read from the spectrum metadata ([`compute_survivors`]).
#[derive(Debug, Default)]
pub struct Survivors {
    /// The kept spectra and their new indices.
    pub kept: Renumber,
    /// Spectra in the metadata facet.
    pub total: usize,
    /// Surviving fragment spectra whose precursor was filtered out (packed layout only).
    pub dangling: usize,
    /// The `id` of every spectrum that was filtered out. A `precursor_id` or a scan's
    /// `spectrum_reference` naming one would point at a spectrum the archive no longer holds.
    dropped_ids: HashSet<String>,
}

/// Read the spectrum metadata facet, apply the RT / MS-level predicates, and return what survives.
///
/// A "dangling precursor" is a SURVIVING fragment spectrum (ms_level ≥ 2) whose `precursor.precursor_id`
/// resolves (via `spectrum.id`) to a spectrum that did NOT survive. We count distinct such fragments.
/// `precursor_id` is the reliable cross-converter link — `precursor.source_index` is often null or,
/// on some native readers, points at the source scan numbering rather than the precursor's `index`.
fn compute_survivors<T: ChunkReader + 'static>(facet: ParquetRecordBatchReaderBuilder<T>, opts: &FilterOpts) -> Result<Survivors> {
    let reader = facet.build().context("opening spectra_metadata")?;

    let mut survivors: BTreeSet<u64> = BTreeSet::new();
    let mut total = 0usize;
    // id → index for every original spectrum (to resolve precursor_id references).
    let mut id_to_index: HashMap<String, u64> = HashMap::new();
    // precursor_id of each SURVIVING fragment (ms_level ≥ 2 with a non-empty precursor_id).
    let mut surviving_frag_pids: Vec<String> = Vec::new();

    let ms_set: BTreeSet<u8> = opts.ms_levels.iter().copied().collect();

    // Spectra without a stored time, which `--rt` leaves out whatever its window.
    let mut untimed = 0usize;
    for batch in reader {
        let batch = batch?;
        let spectrum = facet_view(&batch, "spectrum")
            .ok_or_else(|| anyhow!("spectra_metadata has neither a `spectrum` struct nor an `index` column"))?;
        let spectrum = &spectrum;
        let index = u64_child(spectrum, "index")
            .ok_or_else(|| anyhow!("spectrum.index missing/!uint64"))?;
        let ids = lstr_child(spectrum, "id")?;
        // A predicate over a column that is missing, or that no lossless cast turns into the type it is
        // compared as, must fail rather than default: read as level 0 / NaN, `--ms-level` / `--rt` kept
        // no spectra and still exited 0. Another integer width (`ms_level`) or float width (`time`) is
        // cast; a value that does not fit is refused.
        let time = lossless(spectrum.column_by_name("time"), DataType::is_floating, &DataType::Float64);
        let ms_col = cv_child(spectrum, "ms_level", "MS_1000511_ms_level");
        let ms = lossless(ms_col, DataType::is_integer, &DataType::UInt8);
        if opts.rt.is_some() && time.is_none() {
            bail!(
                "--rt needs a floating-point `time` column in spectra_metadata, found {}",
                spectrum.column_by_name("time").map_or("none".into(), |c| c.data_type().to_string())
            );
        }
        if !ms_set.is_empty() && ms.is_none() {
            bail!(
                "--ms-level needs an integer `ms_level` column in spectra_metadata whose values fit UInt8, \
                 found {}",
                ms_col.map_or("none".into(), |c| c.data_type().to_string())
            );
        }
        let time = time.as_ref().and_then(|t| t.as_any().downcast_ref::<Float64Array>());
        let ms = ms.as_ref().and_then(|m| m.as_any().downcast_ref::<arrow::array::UInt8Array>());
        let precursor = struct_col(&batch, "precursor");
        let pids = precursor.map(|p| lstr_child(p, "precursor_id")).transpose()?.flatten();

        for row in 0..batch.num_rows() {
            total += 1;
            let idx = index.value(row);
            if let Some(ids) = &ids {
                if ids.is_valid(row) {
                    id_to_index.insert(ids.value(row).to_string(), idx);
                }
            }
            let level = ms.map(|m| m.value(row)).unwrap_or(0);
            let mut keep = true;
            if let Some((lo, hi)) = opts.rt {
                // A null time is one the spectrum does not state: no window holds it.
                let t = time.filter(|t| t.is_valid(row)).map(|t| t.value(row));
                untimed += usize::from(t.is_none());
                keep &= t.is_some_and(|t| t >= lo && t <= hi);
            }
            if !ms_set.is_empty() {
                keep &= ms_set.contains(&level);
            }
            if keep {
                survivors.insert(idx);
                if level >= 2 {
                    if let Some(pids) = &pids {
                        if pids.is_valid(row) {
                            let pid = pids.value(row);
                            if !pid.is_empty() {
                                surviving_frag_pids.push(pid.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    if untimed > 0 {
        log::warn!(
            "--rt: {untimed} spectra state no time (a null `time`); no time window holds them and they are left out"
        );
    }
    // A fragment is dangling if its precursor_id resolves to a known spectrum that is NOT a survivor.
    // (Unresolvable precursor_ids are ignored — we cannot tell whether they dangle.)
    let dangling = surviving_frag_pids
        .iter()
        .filter(|pid| {
            id_to_index
                .get(pid.as_str())
                .is_some_and(|src| !survivors.contains(src))
        })
        .count();
    let dropped_ids = id_to_index.into_iter().filter(|(_, index)| !survivors.contains(index)).map(|(id, _)| id).collect();

    Ok(Survivors { kept: Renumber::new(survivors), total, dangling, dropped_ids })
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// Facet classification (schema introspection)
// ══════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone)]
enum Facet {
    /// `spectra_metadata`: top-level `spectrum` struct keyed by `spectrum.index`.
    SpectrumMeta,
    /// `spectra_peaks` / `spectra_data`: one top-level struct (`point`/`chunk`) with a
    /// `spectrum_index` child. Carries the struct field name.
    SpectrumData(String),
    /// `chromatograms_metadata`: keyed by a top-level `index` (v0.7 split layout) or by
    /// `chromatogram.index` in a top-level `chromatogram` struct (pre-0.7).
    ChromatogramMeta,
    /// `chromatograms_data`: a top-level struct with a `chromatogram_index` child + a `time` child.
    ChromatogramData(String),
    /// Per-spectrum vendor facet keyed by a top-level `ordinal` column (scan trailers / wide).
    VendorOrdinal,
    /// v0.7 split layout: `spectra_metadata.parquet`, keyed by a TOP-LEVEL `index`.
    SpectrumMetaFlat,
    /// v0.7 split layout: a per-spectrum secondary facet (scans / precursors / selected_ions),
    /// keyed by a TOP-LEVEL `source_index` referencing `spectra_metadata.index`.
    SpectrumSecondary,
    /// A chromatogram's precursors / selected ions, keyed by `source_index`. Chromatograms are
    /// truncated, never dropped, so every row stays; the facet is re-encoded to shed a count key, and
    /// its references to spectra follow a spectrum filter.
    ChromatogramSecondary,
    /// No spectrum linkage — copy verbatim (run-global vendor status log, etc.).
    RunGlobal,
    /// `wavelength_spectra_metadata`: keyed by a top-level `index`.
    WavelengthMeta,
    /// `wavelength_spectra_metadata_scans`: keyed by a top-level `source_index`.
    WavelengthSecondary,
    /// `wavelength_spectra_data`: a top-level struct with a `wavelength_spectrum_index` child. Carries the
    /// struct field name.
    WavelengthData(String),
}

/// Classify a Parquet facet by its arrow schema. Errors when a facet LOOKS per-spectrum-shaped (a
/// top-level `point`/`chunk`/`peak` struct) but has no key we can map to survivors.
fn classify_facet(bytes: &[u8], fe: &FileEntry) -> Result<Facet> {
    if let DataKind::Other(_) = fe.data_kind {
        return if fe.entity_type == EntityType::Spectrum && has_top_level(bytes, "source_index")? {
            Ok(Facet::SpectrumSecondary)
        } else {
            Ok(Facet::RunGlobal)
        };
    }

    // Wavelength (UV/PDA) facets reference only each other, and are filtered against the surviving
    // wavelength spectra (`run`). Their `source_index` scans facet used to reach the "index does not
    // identify its entity" refusal below and abort every filter, a pure --sdrf included.
    if matches!(fe.entity_type, EntityType::WavelengthSpectrum) {
        if matches!(fe.data_kind, DataKind::Metadata) && has_top_level(bytes, "index")? {
            return Ok(Facet::WavelengthMeta);
        }
        if has_top_level(bytes, "source_index")? {
            return Ok(Facet::WavelengthSecondary);
        }
        if let Some(field) = struct_with_child(bytes, "wavelength_spectrum_index")? {
            return Ok(Facet::WavelengthData(field));
        }
        return Ok(Facet::RunGlobal);
    }
    // v0.7 split layout: trust the index. Schema sniffing cannot distinguish a spectrum's
    // `precursors` facet from a chromatogram's — they have the same columns — and getting it wrong
    // filters the wrong table.
    //
    if matches!(fe.entity_type, EntityType::Spectrum) {
        if has_top_level(bytes, "index")? && matches!(fe.data_kind, DataKind::Metadata) {
            return Ok(Facet::SpectrumMetaFlat);
        }
        // Any per-spectrum secondary, INCLUDING a `data_kind` this build does not know. Keying on
        // the known kinds alone let a future/unknown kind fall through to `RunGlobal` and be copied
        // unfiltered, leaving rows pointing at spectra that no longer exist.
        if has_top_level(bytes, "source_index")? {
            return Ok(Facet::SpectrumSecondary);
        }
    }
    // Flat chromatogram metadata, what the converter writes today. The schema sniffing below knows
    // only the nested `chromatogram` struct, so this was copied verbatim and --rt left its point
    // counts stale.
    if matches!(fe.entity_type, EntityType::Chromatogram)
        && matches!(fe.data_kind, DataKind::Metadata)
        && has_top_level(bytes, "index")?
    {
        return Ok(Facet::ChromatogramMeta);
    }
    if matches!(fe.entity_type, EntityType::Chromatogram) && has_top_level(bytes, "source_index")? {
        return Ok(Facet::ChromatogramSecondary);
    }
    // A facet keyed by `source_index` whose index entry does not say which entity owns it cannot be
    // filtered safely: spectrum and chromatogram secondaries are schema-identical. Copying it
    // verbatim silently leaves orphans, so fail loudly and let the user repair the index.
    if !matches!(fe.entity_type, EntityType::Chromatogram) && has_top_level(bytes, "source_index")? {
        bail!(
            "{} is keyed by `source_index` but the index does not identify its entity \
             (entity_type={:?}, data_kind={:?}); spectrum and chromatogram secondaries are \
             indistinguishable by schema, so filtering it could drop the wrong rows",
            fe.name,
            fe.entity_type,
            fe.data_kind
        );
    }
    classify_facet_by_schema(bytes)
}

/// True when the Parquet schema has `name` as a TOP-LEVEL column (the v0.7 split layout puts a
/// facet's columns at the root; pre-0.7 nested them inside a struct).
fn has_top_level(bytes: &[u8], name: &str) -> Result<bool> {
    Ok(parquet_schema(bytes)?.column_with_name(name).is_some())
}

/// The name of the top-level struct column that has a `child`, if any.
fn struct_with_child(bytes: &[u8], child: &str) -> Result<Option<String>> {
    Ok(parquet_schema(bytes)?
        .fields()
        .iter()
        .find(|f| matches!(f.data_type(), DataType::Struct(children) if children.iter().any(|c| c.name() == child)))
        .map(|f| f.name().clone()))
}

fn classify_facet_by_schema(bytes: &[u8]) -> Result<Facet> {
    let schema = parquet_schema(bytes)?;
    // Peaks/data: a struct field with a `spectrum_index` child.
    for f in schema.fields() {
        if let DataType::Struct(children) = f.data_type() {
            if children.iter().any(|c| c.name() == "spectrum_index") {
                return Ok(Facet::SpectrumData(f.name().clone()));
            }
        }
    }
    // Chromatogram data: a struct with `chromatogram_index`.
    for f in schema.fields() {
        if let DataType::Struct(children) = f.data_type() {
            if children.iter().any(|c| c.name() == "chromatogram_index") {
                return Ok(Facet::ChromatogramData(f.name().clone()));
            }
        }
    }
    // Spectrum metadata: `spectrum` struct with `index`.
    if let Some(f) = schema.column_with_name("spectrum") {
        if let DataType::Struct(children) = f.1.data_type() {
            if children.iter().any(|c| c.name() == "index") {
                return Ok(Facet::SpectrumMeta);
            }
        }
    }
    // Chromatogram metadata: `chromatogram` struct with `index`.
    if let Some(f) = schema.column_with_name("chromatogram") {
        if let DataType::Struct(children) = f.1.data_type() {
            if children.iter().any(|c| c.name() == "index") {
                return Ok(Facet::ChromatogramMeta);
            }
        }
    }
    // Vendor trailers keyed by a top-level `ordinal`.
    if schema.column_with_name("ordinal").is_some() {
        return Ok(Facet::VendorOrdinal);
    }
    // Refuse: a data-shaped top-level struct with no recognizable spectrum key.
    for f in schema.fields() {
        if matches!(f.name().as_str(), "point" | "chunk" | "peak") {
            bail!(
                "unrecognized per-spectrum facet (top-level `{}` struct has no spectrum_index / \
                 chromatogram_index key); refusing to produce an inconsistent file",
                f.name()
            );
        }
    }
    Ok(Facet::RunGlobal)
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// Per-facet processing
// ══════════════════════════════════════════════════════════════════════════════════════════════

/// What a facet's batches go through on their way to the output ([`reencode`]).
type BatchMap<'a> = Box<dyn Fn(&RecordBatch) -> Result<Option<RecordBatch>> + 'a>;

/// Filter/copy one Parquet facet and return the re-encoded bytes. `spectra` `None` copies the spectrum
/// facets' rows as they are, `wavelength` `None` the wavelength facets; otherwise the rows of the kept
/// entities stay, renumbered. The references to filtered-out spectra it nulls are reported once, under
/// the facet's `name`.
fn process_parquet(
    name: &str,
    bytes: &[u8],
    class: Facet,
    spectra: Option<&Survivors>,
    opts: &FilterOpts,
    chrom_kept: Option<&HashMap<u64, Vec<bool>>>,
    wavelength: Option<&Renumber>,
    repair: &FooterRepair,
    mz: Option<MzStep>,
) -> Result<Vec<u8>> {
    let copy = || -> BatchMap { Box::new(|b: &RecordBatch| Ok(Some(b.clone()))) };
    // The rows whose reference to a filtered-out spectrum was nulled, over the whole facet: counted
    // per batch, it was reported once per 1024 rows (24 times on a Thermo run under --ms-level 2).
    let nulled = &Cell::new(0usize);
    // How many points of each summed chromatogram the batches so far held ([`MzStep::Summed`]).
    let summed_at = &std::cell::RefCell::new(HashMap::<u64, usize>::new());
    let (map, mode): (BatchMap, CountMode) = match (class, spectra, wavelength) {
        (Facet::RunGlobal, _, _) => return repair.copy_or_repair(bytes), // verbatim
        (Facet::WavelengthMeta | Facet::WavelengthSecondary | Facet::WavelengthData(_), _, None) => return repair.copy_or_repair(bytes),
        (Facet::WavelengthMeta, _, Some(kept)) => (Box::new(move |b| filter_by_top_key(b, "index", kept)), CountMode::WavelengthMeta),
        (Facet::WavelengthSecondary, _, Some(kept)) => {
            let own = own_index(bytes, kept)?;
            (Box::new(move |b| filter_secondary(b, kept, None, own.as_ref(), nulled)), CountMode::Vendor)
        }
        (Facet::WavelengthData(field), _, Some(kept)) => {
            let f = field.clone();
            (Box::new(move |b| filter_by_struct_key(b, &f, "wavelength_spectrum_index", kept, false)), CountMode::WavelengthData(field))
        }
        // Chromatogram precursor references target chromatograms; RT trims points without
        // removing or renumbering their parent chromatograms.
        (Facet::ChromatogramSecondary, _, _) => (copy(), CountMode::Vendor),
        // `--mz`: a signal facet's batches are cut before the spectrum filter renumbers them, and the
        // metadata refreshed from that cut, so both work on the source's indices.
        (Facet::SpectrumData(field), None, _) if matches!(mz, Some(MzStep::Cut(_))) => {
            let Some(MzStep::Cut(cutter)) = mz else { unreachable!() };
            (Box::new(move |b| Ok(Some(cutter.cut(b)?))), CountMode::SpectrumData(field))
        }
        (Facet::SpectrumData(field), Some(s), _) if matches!(mz, Some(MzStep::Cut(_))) => {
            let Some(MzStep::Cut(cutter)) = mz else { unreachable!() };
            let f = field.clone();
            (Box::new(move |b| filter_by_struct_key(&cutter.cut(b)?, &f, "spectrum_index", &s.kept, false)), CountMode::SpectrumData(field))
        }
        (Facet::SpectrumMetaFlat, spectra, _) if matches!(mz, Some(MzStep::Refresh(..))) => {
            let Some(MzStep::Refresh(data, peaks)) = mz else { unreachable!() };
            let map: BatchMap = Box::new(move |b| {
                let b = crate::mz_cut::refresh_metadata(b, data, peaks)?;
                match spectra {
                    Some(s) => filter_by_top_key(&b, "index", &s.kept),
                    None => Ok(Some(b)),
                }
            });
            (map, CountMode::SpectrumMeta)
        }
        (Facet::SpectrumMeta | Facet::SpectrumMetaFlat, None, _) => (copy(), CountMode::SpectrumMeta),
        (Facet::SpectrumData(field), None, _) => (copy(), CountMode::SpectrumData(field)),
        (Facet::SpectrumSecondary | Facet::VendorOrdinal, None, _) => (copy(), CountMode::Vendor),
        (Facet::SpectrumMeta, Some(s), _) => {
            (Box::new(move |b| filter_by_struct_key(b, "spectrum", "index", &s.kept, true)), CountMode::SpectrumMeta)
        }
        (Facet::SpectrumMetaFlat, Some(s), _) => (Box::new(move |b| filter_by_top_key(b, "index", &s.kept)), CountMode::SpectrumMeta),
        (Facet::SpectrumData(field), Some(s), _) => {
            let f = field.clone();
            (Box::new(move |b| filter_by_struct_key(b, &f, "spectrum_index", &s.kept, false)), CountMode::SpectrumData(field))
        }
        (Facet::SpectrumSecondary, Some(s), _) => {
            let own = own_index(bytes, &s.kept)?;
            (Box::new(move |b| filter_secondary(b, &s.kept, Some(s), own.as_ref(), nulled)), CountMode::Vendor)
        }
        // The Thermo trailer facets' `ordinal` is the spectrum index.
        (Facet::VendorOrdinal, Some(s), _) => (Box::new(move |b| filter_by_top_key(b, "ordinal", &s.kept)), CountMode::Vendor),
        (Facet::ChromatogramData(field), _, _) => {
            let (rt, f) = (opts.rt, field.clone());
            let axis = ChromTimeAxis::from_facet(&ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?, &field)?;
            let summed = match mz {
                Some(MzStep::Summed(values)) => Some(values),
                _ => None,
            };
            let map: BatchMap = Box::new(move |batch| {
                // The summed chromatograms' new intensities first, at the source's point positions.
                let replaced;
                let batch = match summed {
                    Some(values) => {
                        replaced = replace_summed_points(batch, &f, &axis.intensity, values, &mut summed_at.borrow_mut())?;
                        &replaced
                    }
                    None => batch,
                };
                let Some(rt) = rt else { return Ok(Some(batch.clone())) };
                let data = struct_col(batch, &f).ok_or_else(|| anyhow!("expected {f} struct column"))?;
                let Some(mask) = axis.mask(data, rt) else { return Ok(Some(batch.clone())) };
                Ok(Some(filter_record_batch(batch, &mask)?))
            });
            (map, CountMode::ChromatogramData(field))
        }
        (Facet::ChromatogramMeta, _, _) => {
            // Only --rt changes a chromatogram; otherwise copy verbatim, footer counts included.
            let Some(kept) = chrom_kept else {
                return repair.copy_or_repair(bytes);
            };
            let total = kept.values().map(|points| kept_count(points)).sum();
            (Box::new(move |b| Ok(Some(refresh_chrom_point_counts(b, kept)?))), CountMode::ChromatogramMeta(total))
        }
    };
    let out = reencode(bytes, map, mode, repair, || {
        nulled.set(0);
        summed_at.borrow_mut().clear();
        if let Some(MzStep::Cut(cutter)) = mz {
            cutter.reset();
        }
    })?;
    if nulled.get() > 0 {
        log::warn!(
            "{name}: {} rows referenced a filtered-out spectrum (a precursor's parent, or a scan's \
             spectrum_reference); the reference is nulled",
            nulled.get()
        );
    }
    Ok(out)
}

/// What `--mz` does to a facet ([`process_parquet`]): cut a spectrum signal facet's points, or
/// refresh `spectra_metadata` from the cuts of the two signal facets.
#[derive(Clone, Copy)]
enum MzStep<'a> {
    Cut(&'a crate::mz_cut::Cutter<'a>),
    Refresh(Option<&'a crate::mz_cut::FacetPlan>, Option<&'a crate::mz_cut::FacetPlan>),
    /// The chromatogram data facet: the intensities of the summed TIC and base-peak chromatograms,
    /// recomputed from the cut spectra ([`summed_chromatograms`]), by chromatogram index in point order.
    Summed(&'a HashMap<u64, Vec<f64>>),
}

/// The TIC and base-peak chromatograms of an archive that this converter summed over its MS1
/// spectra, with their intensities recomputed from what `--mz` leaves of those spectra.
#[derive(Default)]
struct SummedChromatograms {
    /// New intensities by chromatogram index, one per point in stored order.
    values: HashMap<u64, Vec<f64>>,
    /// Their ids, for the `filter.mz` block.
    ids: Vec<String>,
    /// TIC and base-peak chromatograms that are not such a sum (the source's own, or one whose
    /// points do not match the spectra): copied unchanged.
    kept: Vec<String>,
}

/// Find the summed chromatograms ([`SummedChromatograms`]) and recompute them. A converter-summed
/// TIC or base-peak chromatogram is marked by its data processing — the conversion step of
/// mzpeak-convert (`mzpeak_convert_conversion`, or `…_2` …), which every lane sets on the pair it
/// sums and on nothing it carries from a source — and is taken as one only when its points are,
/// one for one, the archive's MS1 spectra that state a time, in time order: each point's time that
/// spectrum's `time`, its intensity that spectrum's `total_ion_current` (TIC) or
/// `base_peak_intensity` (base peak) as the column holds it. Its new intensities are those columns
/// as `--mz` refreshes them ([`crate::mz_cut::refresh_metadata`]; a spectrum left without a point
/// sums to 0, as the converter sums an empty one). Every other TIC or base-peak chromatogram is
/// left as it is.
fn summed_chromatograms(
    archive: &mut RewriteInput,
    files: &HashMap<String, FileEntry>,
    data: Option<&crate::mz_cut::FacetPlan>,
    peaks: Option<&crate::mz_cut::FacetPlan>,
) -> Result<SummedChromatograms> {
    use arrow::array::AsArray;
    const TIC: &str = "MS:1000235";
    const BPC: &str = "MS:1000628";
    let mut out = SummedChromatograms::default();
    let (Some(meta), Some(chrom_meta), Some(chrom_data)) = (
        find_member(files, EntityType::Spectrum, DataKind::Metadata),
        find_member(files, EntityType::Chromatogram, DataKind::Metadata),
        find_member(files, EntityType::Chromatogram, DataKind::DataArray),
    ) else {
        return Ok(out);
    };
    // The TIC and base-peak chromatograms: (index, id, is TIC, summed by this converter).
    let bytes = archive.read(&chrom_meta.name)?;
    let mut candidates: Vec<(u64, String, bool, bool)> = Vec::new();
    for batch in ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?.build()? {
        let batch = batch?;
        let (Some(index), Some(kind)) = (batch.column_by_name("index").and_then(to_u64), batch.column_by_name("chromatogram_type")) else {
            return Ok(out);
        };
        let kind = arrow::compute::cast(kind, &DataType::LargeUtf8)?;
        let kind = kind.as_string::<i64>();
        let text = |name: &str| -> Result<Option<arrow::array::LargeStringArray>> {
            batch.column_by_name(name).map(|c| Ok(arrow::compute::cast(c, &DataType::LargeUtf8)?.as_string::<i64>().clone())).transpose()
        };
        let (id, processing) = (text("id")?, text("data_processing_id")?);
        for r in 0..batch.num_rows() {
            if !(index.is_valid(r) && kind.is_valid(r) && matches!(kind.value(r), TIC | BPC)) {
                continue;
            }
            let id = id.as_ref().filter(|a| a.is_valid(r)).map_or_else(String::new, |a| a.value(r).to_string());
            let ours = processing.as_ref().filter(|a| a.is_valid(r)).is_some_and(|a| crate::is_numbered_id(a.value(r), crate::CONVERSION_PROCESSING_ID));
            candidates.push((index.value(r), id, kind.value(r) == TIC, ours));
        }
    }
    if candidates.is_empty() {
        return Ok(out);
    }
    // The MS1 spectra that state a time, in index order: time, and (TIC, base peak) before and after.
    let bytes = archive.read(&meta.name)?;
    let mut ms1: Vec<(u64, f64, [Option<f64>; 2], [Option<f64>; 2])> = Vec::new();
    let f64_col = |b: &RecordBatch, name: &str| -> Result<Option<Float64Array>> {
        b.column_by_name(name).map(|c| Ok(arrow::compute::cast(c, &DataType::Float64)?.as_primitive::<arrow::datatypes::Float64Type>().clone())).transpose()
    };
    for batch in ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?.build()? {
        let batch = batch?;
        let refreshed = crate::mz_cut::refresh_metadata(&batch, data, peaks)?;
        let (Some(index), Some(level), Some(time)) = (
            batch.column_by_name("index").and_then(to_u64),
            batch.column_by_name("ms_level").and_then(to_u64),
            f64_col(&batch, "time")?,
        ) else {
            return Ok(out);
        };
        let (tic, bpi) = (f64_col(&batch, "total_ion_current")?, f64_col(&batch, "base_peak_intensity")?);
        let (new_tic, new_bpi) = (f64_col(&refreshed, "total_ion_current")?, f64_col(&refreshed, "base_peak_intensity")?);
        let at = |a: &Option<Float64Array>, r: usize| a.as_ref().filter(|a| a.is_valid(r)).map(|a| a.value(r));
        for r in 0..batch.num_rows() {
            if index.is_valid(r) && level.is_valid(r) && level.value(r) == 1 && time.is_valid(r) {
                ms1.push((index.value(r), time.value(r), [at(&tic, r), at(&bpi, r)], [at(&new_tic, r), at(&new_bpi, r)]));
            }
        }
    }
    // The writer stores a chromatogram's points in time order, so the spectra are taken in that order
    // (index order among equal times).
    ms1.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    // Each candidate's points, as stored: (time, intensity as f64).
    let bytes = archive.read(&chrom_data.name)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes))?;
    let Facet::ChromatogramData(field) = classify_facet(&bytes, chrom_data)? else { return Ok(out) };
    let axis = ChromTimeAxis::from_facet(&builder, &field)?;
    let Some(time_name) = axis.point.clone() else { return Ok(out) };
    let wanted: HashSet<u64> = candidates.iter().filter(|c| c.3).map(|c| c.0).collect();
    let mut points: HashMap<u64, Vec<(f64, Option<f64>)>> = HashMap::new();
    for batch in builder.build()? {
        let batch = batch?;
        let Some(data) = struct_col(&batch, &field) else { return Ok(out) };
        let (Some(index), Some(time)) = (data.column_by_name(CHROMATOGRAM_INDEX_KEY).and_then(to_u64), float_child(data, &time_name)) else {
            return Ok(out);
        };
        let intensity = data.column_by_name(&axis.intensity).map(|c| arrow::compute::cast(c, &DataType::Float64)).transpose()?;
        let intensity = intensity.as_ref().map(|c| c.as_primitive::<arrow::datatypes::Float64Type>());
        for r in 0..data.len() {
            if index.is_valid(r) && wanted.contains(&index.value(r)) && time.is_valid(r) {
                let value = intensity.filter(|a| a.is_valid(r)).map(|a| a.value(r));
                points.entry(index.value(r)).or_default().push((time.value(r), value));
            }
        }
    }
    // The column's type, to compare a stored point with the value the converter summed: a 32-bit
    // float column holds the float32 of the sum.
    let stored_f32 = match builder_type(&bytes, &field) {
        DataType::Struct(fields) => fields.iter().any(|f| f.name() == &axis.intensity && f.data_type() == &DataType::Float32),
        _ => false,
    };
    let as_stored = |v: f64| if stored_f32 { v as f32 as f64 } else { v };
    // Within a 32-bit float's rounding of either side, relative.
    let close = |a: f64, b: f64| a == b || (a - b).abs() <= 1e-6 * a.abs().max(b.abs());
    for (index, id, tic, ours) in candidates {
        let column = usize::from(!tic);
        let own = points.get(&index).filter(|p| {
            ours && p.len() == ms1.len()
                && p.iter().zip(&ms1).all(|((t, v), m)| close(*t, m.1) && close(v.unwrap_or(f64::NAN), as_stored(m.2[column].unwrap_or(0.0))))
        });
        match own {
            Some(_) => {
                out.values.insert(index, ms1.iter().map(|m| m.3[column].unwrap_or(0.0)).collect());
                out.ids.push(id);
            }
            None => out.kept.push(id),
        }
    }
    Ok(out)
}

/// The data type of the `field` struct of a chromatogram data facet's schema.
fn builder_type(bytes: &[u8], field: &str) -> DataType {
    ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))
        .ok()
        .and_then(|b| b.schema().field_with_name(field).ok().map(|f| f.data_type().clone()))
        .unwrap_or(DataType::Null)
}

/// The chromatogram index key of a chromatogram data facet's struct.
const CHROMATOGRAM_INDEX_KEY: &str = "chromatogram_index";

/// One batch of the chromatogram data facet with the `intensity` of every point of a chromatogram in
/// `values` replaced by its new value, in the column's own type; `at` counts the points each
/// chromatogram held in the batches before.
fn replace_summed_points(
    batch: &RecordBatch,
    field: &str,
    intensity: &str,
    values: &HashMap<u64, Vec<f64>>,
    at: &mut HashMap<u64, usize>,
) -> Result<RecordBatch> {
    let data = struct_col(batch, field).ok_or_else(|| anyhow!("expected {field} struct column"))?;
    let index = data.column_by_name(CHROMATOGRAM_INDEX_KEY).and_then(to_u64).ok_or_else(|| anyhow!("{field} has no chromatogram_index"))?;
    let Some(pos) = data.fields().iter().position(|f| f.name() == intensity) else { return Ok(batch.clone()) };
    let old = arrow::compute::cast(data.column(pos), &DataType::Float64)?;
    let old = old.as_any().downcast_ref::<Float64Array>().ok_or_else(|| anyhow!("{field}.{intensity} is not numeric"))?;
    let mut changed = false;
    let new: Float64Array = (0..data.len())
        .map(|r| {
            let own = index.is_valid(r).then(|| index.value(r)).and_then(|i| Some((i, values.get(&i)?)));
            match own {
                Some((i, v)) => {
                    let k = at.entry(i).or_insert(0);
                    let value = v.get(*k).copied();
                    *k += 1;
                    changed = true;
                    value.or_else(|| old.is_valid(r).then(|| old.value(r)))
                }
                None => old.is_valid(r).then(|| old.value(r)),
            }
        })
        .collect();
    if !changed {
        return Ok(batch.clone());
    }
    let mut columns = data.columns().to_vec();
    columns[pos] = arrow::compute::cast(&(Arc::new(new) as ArrayRef), data.fields()[pos].data_type())?;
    let rebuilt = StructArray::try_new(data.fields().clone(), columns, data.nulls().cloned())?;
    let mut cols = batch.columns().to_vec();
    let top = batch.schema().index_of(field)?;
    cols[top] = Arc::new(rebuilt);
    Ok(RecordBatch::try_new(batch.schema(), cols)?)
}

/// How to recompute the per-facet count KVs after filtering.
enum CountMode {
    Preserve,
    SpectrumMeta,
    SpectrumData(String),
    /// Spectrum and chromatogram secondaries and the vendor facets: no entity count (issue #1,
    /// decision D2). Neither rows nor parents is a count of such a table, and the key an older
    /// archive carries (the run total) is not preserved.
    Vendor,
    /// Carries the surviving data-point total, known from the `chromatograms_data` prepass.
    ChromatogramMeta(u64),
    ChromatogramData(String),
    /// One row per wavelength spectrum; its points are the rows' `number_of_data_points`.
    WavelengthMeta,
    WavelengthData(String),
}

/// Stream a Parquet facet through `map` (batch → optional filtered batch), re-encoding to zstd with
/// the original key-value metadata preserved (minus ARROW:schema and the recomputed counts) and the
/// counts refreshed via `append_key_value_metadata`. Every column keeps the source facet's encodings
/// (`apply_encodings`) and the facet its layout (`apply_layout`); on any encoding incompatibility we
/// retry the whole facet with plain zstd (correctness first), calling `restart` first, as `map` sees
/// every batch again.
fn reencode<F>(bytes: &[u8], map: F, mode: CountMode, repair: &FooterRepair, restart: impl Fn()) -> Result<Vec<u8>>
where
    F: Fn(&RecordBatch) -> Result<Option<RecordBatch>>,
{
    match reencode_inner(bytes, &map, &mode, repair, true) {
        Ok(v) => Ok(v),
        Err(_) => {
            restart();
            reencode_inner(bytes, &map, &mode, repair, false)
        }
    }
}

fn reencode_inner<F>(bytes: &[u8], map: &F, mode: &CountMode, repair: &FooterRepair, fancy: bool) -> Result<Vec<u8>>
where
    F: Fn(&RecordBatch) -> Result<Option<RecordBatch>>,
{
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    // The writer gets the schema without its schema-level metadata. arrow-rs folds the source footer's
    // key-value pairs into `builder.schema()`, and ArrowWriter serialises that schema into
    // ARROW:schema, where Arrow C++ and pyarrow read the pre-filter counts back as the schema metadata.
    // The key-value list preserved below carries everything else.
    let source_schema = builder.schema().as_ref().clone().with_metadata(arrow::datatypes::Metadata::default());
    let mut schema = match &repair.ion_ownership {
        Some(plan) => plan.schema(&source_schema),
        None => source_schema,
    };
    if repair.default_entity_processing.is_some() {
        schema = mzpeak_prototyping::writer::nullable_entity_processing_schema(&schema);
    }
    let schema = Arc::new(schema);
    let orig_kv: Vec<KeyValue> = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .map(|v| v.clone())
        .unwrap_or_default();
    let source = builder.metadata().clone();
    let signal_key = match mode {
        CountMode::SpectrumData(field) => Some((mzpeak_prototyping::constants::SPECTRUM_ARRAY_INDEX, field)),
        CountMode::ChromatogramData(field) => Some((mzpeak_prototyping::constants::CHROMATOGRAM_ARRAY_INDEX, field)),
        CountMode::WavelengthData(field) => Some((mzpeak_prototyping::constants::WAVELENGTH_SPECTRUM_ARRAY_INDEX, field)),
        _ => None,
    };
    let signal_index = signal_key.map(|(key, _)| axis_index(&source, key)).transpose()?.flatten();
    let intensity = signal_key.zip(signal_index.as_ref())
        .and_then(|((_, field), index)| axis_buffer(index, field, "MS:1000515", "chunk_secondary"))
        .map_or("intensity", |(name, _)| name);
    // Further intensity columns of a spectrum facet (a third-party layout may hold the intensities of
    // one row in another column): a row's point count is its first non-null intensity list.
    let alternates: Vec<String> = match (signal_key, signal_index.as_ref()) {
        (Some((_, field)), Some(index)) if matches!(mode, CountMode::SpectrumData(_)) => index["entries"].as_array().into_iter().flatten()
            .filter(|e| e["array_type"] == "MS:1000515" && e["buffer_format"] == "chunk_secondary")
            .filter_map(|e| e["path"].as_str()?.split_once('.').filter(|(root, _)| root == field).map(|(_, c)| c.to_string()))
            .filter(|c| c != intensity)
            .collect(),
        _ => Vec::new(),
    };
    let reader = builder.build()?;

    // Preserve original KV except ARROW:schema (regenerated) and the count keys we recompute.
    let count_keys = [
        "spectrum_count",
        "spectrum_data_point_count",
        "chromatogram_count",
        "chromatogram_data_point_count",
        "wavelength_spectrum_count",
        "wavelength_spectrum_data_point_count",
    ];
    let array_index = repair.array_index.as_ref();
    let preserved: Vec<KeyValue> = orig_kv
        .into_iter()
        .filter(|kv| kv.key != "ARROW:schema"
            && array_index.is_none_or(|updated| kv.key != updated.key)
            && (matches!(mode, CountMode::Preserve) || !count_keys.contains(&kv.key.as_str())))
        .chain(array_index.cloned())
        .map(|mut kv| -> Result<KeyValue> {
            if repair.migrate_grid {
                if let Some(raw) = kv.value.as_mut() {
                    if let Some(new) = legacy_grid_alias(raw) {
                        *raw = new.into();
                    } else if let Ok(mut value) = serde_json::from_str(raw) {
                        validate_grid_json(&value)?;
                        let changed = migrate_grid_json(&mut value);
                        let cv_list = kv.key == mzpeak_prototyping::constants::CV_LIST_KEY && value.is_array();
                        if cv_list {
                            upgrade_grid_cv_list(&mut value)?;
                        }
                        if changed || cv_list {
                            *raw = value.to_string();
                        }
                    }
                }
            }
            Ok(kv)
        })
        .collect::<Result<_>>()?;

    let mut props = WriterProperties::builder()
        // The converter's level (9 by default, `--zstd-level` wins), so a rewrite of an archive this
        // version wrote comes out at its source's size; through 0.19.x a fixed 5.
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(ZSTD_LEVEL.load(std::sync::atomic::Ordering::Relaxed)).unwrap()))
        .set_key_value_metadata(Some(preserved))
        .set_statistics_enabled(parquet::file::properties::EnabledStatistics::Page)
        .set_offset_index_disabled(false);
    if fancy {
        props = apply_layout(apply_encodings(props, &source), &source, mode);
    }
    let props = props.build();
    // The writer's row groups end at the byte cap as well as parquet's row cap, as every convert
    // lane's do: re-grouping a filtered chunk facet by rows alone merges its bounded groups back
    // into oversized ones (a million chunk rows are gigabytes).
    let mut row_groups = RowGroupCutter::new(props.max_row_group_row_count(), row_group_max_bytes(None));

    let mut buf: Vec<u8> = Vec::new();
    let mut rows: u64 = 0;
    let mut points: u64 = 0;
    let mut keys: BTreeSet<u64> = BTreeSet::new();
    {
        let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(unbounded_rows(props)))?;
        for batch in reader {
            let mut batch = batch?;
            if let Some(plan) = &repair.ion_ownership {
                batch = plan.apply(batch)?;
            }
            let Some(out) = map(&batch)? else { continue };
            if out.num_rows() == 0 {
                continue;
            }
            let out = if repair.migrate_grid {
                let cols = out.columns().iter().map(migrate_grid_column).collect::<Result<Vec<_>>>()?;
                RecordBatch::try_new(out.schema(), cols)?
            } else {
                out
            };
            let out = if let Some(columns) = &repair.open_grid {
                if let Some((updated, recovered_scale)) = columns.repair(&out)? {
                    repair.scale_applied.set(repair.scale_applied.get() || recovered_scale);
                    updated
                } else {
                    out
                }
            } else {
                out
            };
            let out = if repair.repair_faims {
                repair_legacy_faims_params(&out)?.unwrap_or(out)
            } else {
                out
            };
            let out = if repair.classify_activation {
                classify_unstated_activation(&out)?.unwrap_or(out)
            } else {
                out
            };
            let out = if let Some(default) = repair.default_entity_processing.as_deref() {
                let normalized = mzpeak_prototyping::writer::omit_default_entity_processing(&out, default)?.unwrap_or(out);
                RecordBatch::try_new(schema.clone(), normalized.columns().to_vec())?
            } else {
                out
            };
            accumulate_counts(&out, mode, intensity, &alternates, &mut rows, &mut points, &mut keys);
            write_row_groups(&mut writer, &mut row_groups, out, None)?;
        }
        // Append the recomputed counts as footer KV.
        for (k, v) in count_kvs(mode, rows, points, &keys) {
            writer.append_key_value_metadata(KeyValue::new(k, v));
        }
        writer.close()?;
    }
    Ok(buf)
}

/// Accumulate row / data-point / distinct-key counts from a filtered batch per `CountMode`.
fn accumulate_counts(
    batch: &RecordBatch,
    mode: &CountMode,
    intensity: &str,
    alternates: &[String],
    rows: &mut u64,
    points: &mut u64,
    keys: &mut BTreeSet<u64>,
) {
    *rows += batch.num_rows() as u64;
    match mode {
        CountMode::SpectrumMeta => {
            if let Some(s) = struct_col(batch, "spectrum") {
                if let Some(idx) = u64_child(s, "index") {
                    for r in 0..idx.len() {
                        keys.insert(idx.value(r));
                    }
                }
            }
        }
        CountMode::SpectrumData(field) => {
            if let Some(s) = struct_col(batch, field) {
                if let Some(idx) = u64_child(s, "spectrum_index") {
                    for r in 0..idx.len() {
                        keys.insert(idx.value(r));
                    }
                }
                // point layout: one row per data point; chunk layout: sum the intensity-list items.
                match spectrum_points(s, intensity, alternates) {
                    Some(n) => *points += n,
                    None => *points += batch.num_rows() as u64,
                }
            }
        }
        CountMode::ChromatogramData(field) => {
            if let Some(s) = struct_col(batch, field) {
                if let Some(idx) = u64_child(s, "chromatogram_index") {
                    for r in 0..idx.len() {
                        keys.insert(idx.value(r));
                    }
                }
                // point layout → one point per row; chunk layout → sum of the intensity list lengths.
                match intensity_list_len(s, intensity) {
                    Some(n) => *points += n,
                    None => *points += batch.num_rows() as u64,
                }
            }
        }
        CountMode::WavelengthMeta => {
            if let Some(n) = batch.column_by_name("number_of_data_points").and_then(to_u64) {
                *points += (0..n.len()).filter(|&r| n.is_valid(r)).map(|r| n.value(r)).sum::<u64>();
            }
        }
        CountMode::WavelengthData(field) => {
            if let Some(s) = struct_col(batch, field) {
                if let Some(idx) = u64_child(s, "wavelength_spectrum_index") {
                    for r in 0..idx.len() {
                        keys.insert(idx.value(r));
                    }
                }
                match intensity_list_len(s, intensity) {
                    Some(n) => *points += n,
                    None => *points += batch.num_rows() as u64,
                }
            }
        }
        CountMode::Preserve | CountMode::Vendor | CountMode::ChromatogramMeta(_) => {}
    }
}

/// Total item-count of the `intensity` list child in a `chunk`-style struct (the data-point count for
/// a chunk-layout facet). `intensity` is always a populated plain list, unlike the m/z/time value list
/// which may be empty when a numpress transform is active. Returns None for point-layout structs
/// (scalar `intensity`), where the data-point count is the row count.
/// A spectrum signal batch's points: [`intensity_list_len`], or, with further intensity columns,
/// each row's first non-null intensity list.
fn spectrum_points(s: &StructArray, intensity: &str, alternates: &[String]) -> Option<u64> {
    if alternates.is_empty() {
        return intensity_list_len(s, intensity);
    }
    let lists: Vec<Vec<Option<u64>>> = std::iter::once(intensity).chain(alternates.iter().map(String::as_str))
        .filter_map(|name| s.column_by_name(name))
        .filter_map(|col| {
            let offsets: Vec<i64> = match col.data_type() {
                DataType::LargeList(_) => col.as_any().downcast_ref::<LargeListArray>()?.value_offsets().to_vec(),
                DataType::List(_) => col.as_any().downcast_ref::<arrow::array::ListArray>()?.value_offsets().iter().map(|&o| o as i64).collect(),
                _ => return None,
            };
            Some((0..col.len()).map(|r| col.is_valid(r).then(|| (offsets[r + 1] - offsets[r]) as u64)).collect())
        })
        .collect();
    if lists.is_empty() {
        return None;
    }
    Some((0..s.len()).map(|r| lists.iter().find_map(|l| l[r]).unwrap_or(0)).sum())
}

fn intensity_list_len(s: &StructArray, name: &str) -> Option<u64> {
    let col = s.column_by_name(name)?;
    match col.data_type() {
        DataType::LargeList(_) => {
            let l = col.as_any().downcast_ref::<arrow::array::LargeListArray>()?;
            Some((l.value_offsets().last().copied().unwrap_or(0)
                - l.value_offsets().first().copied().unwrap_or(0)) as u64)
        }
        DataType::List(_) => {
            let l = col.as_any().downcast_ref::<arrow::array::ListArray>()?;
            Some((l.value_offsets().last().copied().unwrap_or(0)
                - l.value_offsets().first().copied().unwrap_or(0)) as u64)
        }
        _ => None,
    }
}

/// The `intensity`-list length of a single chunk row (chunk-layout point count for that chunk).
fn intensity_row_len(s: &StructArray, name: &str, row: usize) -> u64 {
    let Some(col) = s.column_by_name(name) else { return 1 };
    if let Some(l) = col.as_any().downcast_ref::<arrow::array::LargeListArray>() {
        (l.value_offsets()[row + 1] - l.value_offsets()[row]) as u64
    } else if let Some(l) = col.as_any().downcast_ref::<arrow::array::ListArray>() {
        (l.value_offsets()[row + 1] - l.value_offsets()[row]) as u64
    } else {
        1
    }
}

/// The count KV pairs to append to the footer for this facet (issue #1, decisions D1 and D2). A data
/// facet's entity count is one past the largest index left in it, 0 when empty, as the writer stamps
/// it: the survivors are numbered 0..n-1, but a data facet holds only the spectra with points in it.
fn count_kvs(mode: &CountMode, rows: u64, points: u64, keys: &BTreeSet<u64>) -> Vec<(String, String)> {
    let bound = keys.last().map_or(0, |max| max + 1).to_string();
    match mode {
        CountMode::SpectrumMeta => vec![("spectrum_count".into(), rows.to_string())],
        CountMode::SpectrumData(_) => vec![
            ("spectrum_count".into(), bound),
            ("spectrum_data_point_count".into(), points.to_string()),
        ],
        CountMode::WavelengthMeta => vec![
            ("wavelength_spectrum_count".into(), rows.to_string()),
            ("wavelength_spectrum_data_point_count".into(), points.to_string()),
        ],
        CountMode::WavelengthData(_) => vec![
            ("wavelength_spectrum_count".into(), bound),
            ("wavelength_spectrum_data_point_count".into(), points.to_string()),
        ],
        CountMode::Preserve | CountMode::Vendor => vec![],
        CountMode::ChromatogramMeta(total) => vec![
            ("chromatogram_count".into(), rows.to_string()),
            ("chromatogram_data_point_count".into(), total.to_string()),
        ],
        CountMode::ChromatogramData(_) => vec![
            ("chromatogram_count".into(), bound),
            ("chromatogram_data_point_count".into(), points.to_string()),
        ],
    }
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// Row filters
// ══════════════════════════════════════════════════════════════════════════════════════════════

/// Keep rows whose `<field>.<key>` (a uint64 child) is a kept index, and renumber it. `keep_null_key`
/// decides rows whose key is null (metadata keeps them defensively; data facets drop them — they must
/// have a key).
fn filter_by_struct_key(
    batch: &RecordBatch,
    field: &str,
    key: &str,
    kept: &Renumber,
    keep_null_key: bool,
) -> Result<Option<RecordBatch>> {
    let s = struct_col(batch, field)
        .ok_or_else(|| anyhow!("expected `{field}` struct column"))?;
    let idx = u64_child(s, key)
        .ok_or_else(|| anyhow!("expected uint64 `{field}.{key}`"))?;
    let mask: BooleanArray = (0..idx.len())
        .map(|r| {
            if idx.is_null(r) {
                Some(keep_null_key)
            } else {
                Some(kept.contains(idx.value(r)))
            }
        })
        .collect();
    let out = filter_record_batch(batch, &mask)?;
    let pos = out.schema().index_of(field)?;
    let s = struct_col(&out, field).expect("filtering keeps the struct");
    let child = s.fields().iter().position(|f| f.name() == key).expect("the key child was read above");
    let renumbered = replace_struct_child(s, child, map_indices(s.column(child), |old| kept.get(old))?)?;
    let mut cols = out.columns().to_vec();
    cols[pos] = Arc::new(renumbered);
    Ok(Some(RecordBatch::try_new(out.schema(), cols)?))
}

/// Keep rows whose top-level `key` column (coerced to u64) is a kept index, and renumber it.
fn filter_by_top_key(batch: &RecordBatch, key: &str, kept: &Renumber) -> Result<Option<RecordBatch>> {
    let col = batch
        .column_by_name(key)
        .ok_or_else(|| anyhow!("expected `{key}` column"))?;
    let idx = to_u64(col).ok_or_else(|| anyhow!("`{key}` is not an integer column"))?;
    let mask: BooleanArray = (0..idx.len())
        .map(|r| Some(!idx.is_null(r) && kept.contains(idx.value(r))))
        .collect();
    let out = filter_record_batch(batch, &mask)?;
    Ok(Some(renumber_column(&out, key, kept)?))
}

/// One batch of a spectrum or wavelength-spectrum secondary (scans, precursors, selected ions,
/// products): the rows of kept entities, `source_index` renumbered, their references to other spectra
/// remapped (`spectra`, [`remap_references`], counting the rows that lose one in `nulled`), and the
/// facet's own row index (`own`, [`own_index`]) renumbered.
fn filter_secondary(
    batch: &RecordBatch,
    kept: &Renumber,
    spectra: Option<&Survivors>,
    own: Option<&(&'static str, Renumber)>,
    nulled: &Cell<usize>,
) -> Result<Option<RecordBatch>> {
    let Some(mut out) = filter_by_top_key(batch, "source_index", kept)? else { return Ok(None) };
    if let Some(spectra) = spectra {
        out = remap_references(&out, spectra, nulled)?;
    }
    if let Some((column, renumber)) = own {
        out = renumber_column(&out, column, renumber)?;
    }
    Ok(Some(out))
}

/// A secondary facet's own 0-based row index — a scans facet's `scan_index`, a products facet's
/// `product_index` — over the rows whose `source_index` is kept, renumbered like the entities it
/// belongs to: the spec asks it too to increment by 1 per entry. Read ahead of the rewrite, as the
/// new numbers depend on every kept row. `None` when the facet has no such column.
fn own_index(bytes: &[u8], kept: &Renumber) -> Result<Option<(&'static str, Renumber)>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    let schema = builder.schema().clone();
    let Some(own) = ["scan_index", "product_index"].into_iter().find(|c| schema.column_with_name(c).is_some()) else {
        return Ok(None);
    };
    let mask = ProjectionMask::roots(builder.parquet_schema(), [schema.index_of("source_index")?, schema.index_of(own)?]);
    let mut values = Vec::new();
    for batch in builder.with_projection(mask).build()? {
        let batch = batch?;
        let (Some(source), Some(index)) =
            (batch.column_by_name("source_index").and_then(to_u64), batch.column_by_name(own).and_then(to_u64))
        else {
            bail!("`source_index` or `{own}` is not an integer column");
        };
        values.extend((0..batch.num_rows()).filter(|&r| source.is_valid(r) && index.is_valid(r) && kept.contains(source.value(r))).map(|r| index.value(r)));
    }
    Ok(Some((own, Renumber::new(values))))
}

/// Point a kept row's references to other spectra at their new indices. `precursor_index` — the
/// parent spectrum of a precursor or a selected ion — takes the parent's new index, and null when the
/// parent was filtered out (the spec: null when that spectrum is not in the archive); `precursor_id`
/// goes with it. A `precursor_id` or a scan's `spectrum_reference` naming a filtered-out spectrum by
/// id is nulled as well. A reference the archive cannot resolve (another run's spectrum, a USI) is
/// kept, as is a `precursor_id` whose `precursor_index` the source left null. A facet without these
/// columns passes through untouched. The rows that lose a reference are added to `nulled`, which
/// [`process_parquet`] reports once for the facet.
fn remap_references(batch: &RecordBatch, spectra: &Survivors, nulled: &Cell<usize>) -> Result<RecordBatch> {
    let parent = batch
        .column_by_name("precursor_index")
        .map(|c| to_u64(c).ok_or_else(|| anyhow!("precursor_index is {}, not an integer column", c.data_type())))
        .transpose()?;
    let parent_gone = |r: usize| parent.as_ref().is_some_and(|p| p.is_valid(r) && !spectra.kept.contains(p.value(r)));
    let mut cols = batch.columns().to_vec();
    // The rows that lose a reference, for the warning.
    let mut touched: Vec<bool> = (0..batch.num_rows()).map(parent_gone).collect();
    for (at, field) in batch.schema().fields().iter().enumerate() {
        let name = field.name().as_str();
        if name == "precursor_index" {
            cols[at] = map_indices(&cols[at], |old| spectra.kept.get(old))?;
        } else if name == "precursor_id" || name == "spectrum_reference" {
            let ids = arrow::compute::cast(&cols[at], &DataType::LargeUtf8)?;
            let ids = ids.as_any().downcast_ref::<arrow::array::LargeStringArray>().expect("cast to LargeUtf8");
            let gone: BooleanArray = (0..ids.len())
                .map(|r| {
                    let named = ids.is_valid(r) && spectra.dropped_ids.contains(ids.value(r));
                    touched[r] |= named;
                    Some(ids.is_valid(r) && (named || (name == "precursor_id" && parent_gone(r))))
                })
                .collect();
            cols[at] = arrow::compute::nullif(&cols[at], &gone)?;
        }
    }
    nulled.set(nulled.get() + touched.iter().filter(|t| **t).count());
    Ok(RecordBatch::try_new(batch.schema(), cols)?)
}

/// `batch` with its top-level index column `name` renumbered through `kept`.
fn renumber_column(batch: &RecordBatch, name: &str, kept: &Renumber) -> Result<RecordBatch> {
    let at = batch.schema().index_of(name)?;
    let mut cols = batch.columns().to_vec();
    cols[at] = map_indices(&cols[at], |old| kept.get(old))?;
    Ok(RecordBatch::try_new(batch.schema(), cols)?)
}

/// An integer index column with each value `v` replaced by `new(v)`, null where that is `None`, in
/// the column's own type.
fn map_indices(col: &ArrayRef, new: impl Fn(u64) -> Option<u64>) -> Result<ArrayRef> {
    let old = to_u64(col).ok_or_else(|| anyhow!("an index column of type {} is not an integer column", col.data_type()))?;
    let mapped: UInt64Array = old.iter().map(|v| v.and_then(&new)).collect();
    let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
    Ok(arrow::compute::cast_with_options(&mapped, col.data_type(), &opts)?)
}

fn legacy_grid_alias(value: &str) -> Option<&'static str> {
    match value {
        "MS:9999001" => Some("MS:1004030"),
        "MS:9999002" => Some("MS:1004031"),
        _ => None,
    }
}

fn validate_grid_json(value: &serde_json::Value) -> Result<()> {
    match value {
        serde_json::Value::Array(items) => items.iter().try_for_each(validate_grid_json),
        serde_json::Value::Object(object) => {
            let model = ["accession", "model", "grid_type", "transform"].into_iter()
                .filter_map(|key| object.get(key)?.as_str())
                .find_map(|value| legacy_grid_alias(value).map(|_| value));
            if let Some(model) = model {
                let width = if model == "MS:9999001" { 4 } else { 7 };
                for key in ["parameters", "transform_params", "value"] {
                    if let Some(values) = object.get(key).and_then(|v| v.as_array()) {
                        if values.len() != width || !values.iter().all(|v| v.as_f64().is_some_and(f64::is_finite)) {
                            bail!("legacy Bruker grid {model} has invalid coefficients; reconvert from the source .d");
                        }
                    }
                }
            }
            object.values().try_for_each(validate_grid_json)
        }
        _ => Ok(()),
    }
}

fn migrate_grid_json(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => {
            if let Some(new) = legacy_grid_alias(s) {
                *s = new.into();
                true
            } else {
                false
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().map(migrate_grid_json).fold(false, |a, b| a | b),
        serde_json::Value::Object(object) => object.values_mut().map(migrate_grid_json).fold(false, |a, b| a | b),
        _ => false,
    }
}

fn declare_grid_upgrade(index: &mut serde_json::Value) -> Result<()> {
    let metadata = index["metadata"].as_object_mut().ok_or_else(|| anyhow!("expected metadata object"))?;
    upgrade_grid_cv_list(metadata.entry("cv_list").or_insert_with(|| serde_json::json!([])))?;
    let transforms = metadata.entry("transformations").or_insert_with(|| serde_json::json!([])).as_array_mut()
        .ok_or_else(|| anyhow!("expected transformations array"))?;
    let label = serde_json::json!("archive-rewrite:bruker-grid-cv-accessions");
    if !transforms.contains(&label) {
        transforms.push(label);
    }
    Ok(())
}

fn upgrade_grid_cv_list(list: &mut serde_json::Value) -> Result<()> {
    let list = list.as_array_mut().ok_or_else(|| anyhow!("expected cv_list array"))?;
    let cv = serde_json::to_value(mzpeak_prototyping::param::ms_cv_entry())?;
    let version = |entry: &serde_json::Value| -> Vec<u32> {
        entry["version"].as_str().unwrap_or_default().split('.').filter_map(|v| v.parse().ok()).collect()
    };
    if let Some(existing) = list.iter_mut().find(|cv| cv["id"] == "MS") {
        if version(existing) < version(&cv) {
            *existing = cv;
        }
    } else {
        list.push(cv);
    }
    Ok(())
}

/// Rewrite legacy CURIE strings without touching numeric signal, coefficients, or grid indices.
fn migrate_grid_column(column: &ArrayRef) -> Result<ArrayRef> {
    use arrow::array::{AsArray, ListArray, StringArray, LargeStringArray};
    let grid_struct = |fields: &arrow::datatypes::Fields| {
        fields.iter().any(|field| field.name() == "grid_type")
    };
    match column.data_type() {
        DataType::Utf8 => Ok(Arc::new(column.as_string::<i32>().iter()
            .map(|value| value.map(|v| legacy_grid_alias(v).unwrap_or(v))).collect::<StringArray>())),
        DataType::LargeUtf8 => Ok(Arc::new(column.as_string::<i64>().iter()
            .map(|value| value.map(|v| legacy_grid_alias(v).unwrap_or(v))).collect::<LargeStringArray>())),
        DataType::Struct(fields) => {
            let array = column.as_struct();
            let columns = fields.iter().zip(array.columns()).map(|(field, child)| {
                if grid_struct(fields) && field.name() != "grid_type" {
                    Ok(child.clone())
                } else {
                    migrate_grid_column(child)
                }
            }).collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(StructArray::try_new(fields.clone(), columns, array.nulls().cloned())?))
        }
        DataType::List(field) if matches!(field.data_type(), DataType::Struct(_)) => {
            let array = column.as_list::<i32>();
            Ok(Arc::new(ListArray::try_new(field.clone(), array.offsets().clone(),
                migrate_grid_column(array.values())?, array.nulls().cloned())?))
        }
        DataType::LargeList(field) if matches!(field.data_type(), DataType::Struct(_)) => {
            let array = column.as_list::<i64>();
            Ok(Arc::new(LargeListArray::try_new(field.clone(), array.offsets().clone(),
                migrate_grid_column(array.values())?, array.nulls().cloned())?))
        }
        _ => Ok(column.clone()),
    }
}

/// An early Thermo writer paired the FAIMS name with the SpectrumMill accession.
fn repair_legacy_faims_params(batch: &RecordBatch) -> Result<Option<RecordBatch>> {
    use arrow::array::{AsArray, GenericListArray, GenericStringArray, OffsetSizeTrait};

    fn repair_list<O: OffsetSizeTrait>(array: &GenericListArray<O>) -> Result<Option<ArrayRef>> {
        fn repair_accessions<O: OffsetSizeTrait>(
            names: &ArrayRef,
            accessions: &GenericStringArray<O>,
        ) -> Option<ArrayRef> {
            use mzpeak_prototyping::param::{
                FAIMS_COMPENSATION_VOLTAGE_NAME, FAIMS_COMPENSATION_VOLTAGE_TEXT, LEGACY_FAIMS_ACCESSION,
            };

            let small_names = names.as_string_opt::<i32>();
            let large_names = names.as_string_opt::<i64>();
            let legacy_name = |i| {
                if names.is_null(i) {
                    return None;
                }
                small_names.map(|a| a.value(i)).or_else(|| large_names.map(|a| a.value(i)))
            };
            let mut changed = false;
            let accessions: GenericStringArray<O> = accessions.iter().enumerate()
                .map(|(i, accession)| {
                    if accession == Some(LEGACY_FAIMS_ACCESSION)
                        && legacy_name(i) == Some(FAIMS_COMPENSATION_VOLTAGE_NAME)
                    {
                        changed = true;
                        Some(FAIMS_COMPENSATION_VOLTAGE_TEXT)
                    } else {
                        accession
                    }
                })
                .collect();
            changed.then(|| Arc::new(accessions) as ArrayRef)
        }

        let Some(values) = array.values().as_struct_opt() else { return Ok(None) };
        let Some(names) = values.column_by_name("name") else { return Ok(None) };
        let Some(i) = values.fields().iter().position(|f| matches!(f.name().as_str(), "accession" | "curie"))
            else { return Ok(None) };
        let current = values.column(i);
        let corrected = current.as_string_opt::<i32>().and_then(|a| repair_accessions(names, a))
            .or_else(|| current.as_string_opt::<i64>().and_then(|a| repair_accessions(names, a)));
        let Some(corrected) = corrected else { return Ok(None) };
        let mut columns = values.columns().to_vec();
        columns[i] = corrected;
        let values = StructArray::try_new(values.fields().clone(), columns, values.nulls().cloned())?;
        let (DataType::List(field) | DataType::LargeList(field)) = array.data_type() else { unreachable!() };
        let list = GenericListArray::try_new(field.clone(), array.offsets().clone(), Arc::new(values), array.nulls().cloned())?;
        Ok(Some(Arc::new(list)))
    }

    let Some(i) = batch.schema().index_of("parameters").ok() else { return Ok(None) };
    let column = batch.column(i);
    let corrected = if let Some(list) = column.as_list_opt::<i32>() {
        repair_list(list)?
    } else if let Some(list) = column.as_list_opt::<i64>() {
        repair_list(list)?
    } else {
        None
    };
    let Some(corrected) = corrected else { return Ok(None) };
    let mut columns = batch.columns().to_vec();
    columns[i] = corrected;
    Ok(Some(RecordBatch::try_new(batch.schema(), columns)?))
}

/// Draft 6 `precursor_activation_must` for an archive written before 0.19.0-rc.4: a spectrum
/// precursor's activation group that is there (a parameter, an energy or another promoted value) but
/// states no dissociation method gets MS:1000044 `dissociation method`, the broad root term, appended
/// to its `parameters` (as the writer now does, [`mzpeak_prototyping::param::is_dissociation_method`]).
/// A method counts as stated by any parameter or promoted string column (whatever the mapping names
/// it) whose accession is the root or a PSI-MS child. A null group, or one with nothing in it, gets the
/// root too (since 0.19.0): the rule applies to every spectrum precursor, and the root states no more
/// than "some dissociation method". `None`: nothing to change.
fn classify_unstated_activation(batch: &RecordBatch) -> Result<Option<RecordBatch>> {
    use arrow::array::{AsArray, GenericListArray, OffsetSizeTrait, new_null_array};
    use mzpeak_prototyping::param::{CURIE, DISSOCIATION_METHOD, is_dissociation_method};

    fn method(s: Option<&str>) -> bool {
        s.and_then(|s| s.parse::<CURIE>().ok()).is_some_and(|c| is_dissociation_method(&c))
    }
    fn strings(a: &ArrayRef, i: usize) -> Option<&str> {
        if a.is_null(i) {
            return None;
        }
        a.as_string_opt::<i32>().map(|s| s.value(i)).or_else(|| a.as_string_opt::<i64>().map(|s| s.value(i)))
    }
    fn string_like(dt: &DataType, s: &str) -> ArrayRef {
        match dt {
            DataType::LargeUtf8 => Arc::new(arrow::array::LargeStringArray::from(vec![s])),
            DataType::Utf8 => Arc::new(arrow::array::StringArray::from(vec![s])),
            dt => new_null_array(dt, 1),
        }
    }
    // The writer's parameter for an empty value: a value struct that is there, with null members.
    fn empty_row(field: &Field) -> ArrayRef {
        match (field.name().as_str(), field.data_type()) {
            ("accession" | "curie", dt) => string_like(dt, &DISSOCIATION_METHOD.to_string()),
            ("name", dt) => string_like(dt, "dissociation method"),
            (_, DataType::Struct(children)) => {
                Arc::new(StructArray::new(children.clone(), children.iter().map(|c| empty_row(c)).collect(), None))
            }
            (_, dt) => new_null_array(dt, 1),
        }
    }
    fn classify<O: OffsetSizeTrait>(activation: &StructArray, at: usize, list: &GenericListArray<O>) -> Result<Option<ArrayRef>> {
        let Some(values) = list.values().as_struct_opt() else { return Ok(None) };
        let Some(accessions) = values.column_by_name("accession").or_else(|| values.column_by_name("curie")) else {
            return Ok(None);
        };
        let promoted: Vec<&ArrayRef> = activation.columns().iter().enumerate().filter(|(j, _)| *j != at).map(|(_, c)| c).collect();
        let offsets = list.value_offsets();
        let mut needs = vec![false; list.len()];
        for (row, need) in needs.iter_mut().enumerate() {
            let (start, end) = (offsets[row].as_usize(), offsets[row + 1].as_usize());
            let stated = !activation.is_null(row)
                && ((start..end).any(|j| method(strings(accessions, j))) || promoted.iter().any(|c| method(strings(c, row))));
            *need = !stated;
        }
        if !needs.contains(&true) {
            return Ok(None);
        }
        let DataType::Struct(fields) = values.data_type() else { return Ok(None) };
        let root = StructArray::try_new(fields.clone(), fields.iter().map(|f| empty_row(f)).collect(), None)?;
        let mut picks: Vec<(usize, usize)> = Vec::new();
        let mut new_offsets: Vec<O> = vec![O::usize_as(0)];
        for (row, need) in needs.iter().enumerate() {
            picks.extend((offsets[row].as_usize()..offsets[row + 1].as_usize()).map(|j| (0, j)));
            if *need {
                picks.push((1, 0));
            }
            new_offsets.push(O::usize_as(picks.len()));
        }
        let values = arrow::compute::interleave(&[values as &dyn Array, &root as &dyn Array], &picks)?;
        let (DataType::List(field) | DataType::LargeList(field)) = list.data_type() else { unreachable!() };
        // A row that gains the term is a list that is there.
        let nulls = list.nulls().map(|n| arrow::buffer::NullBuffer::from_iter(n.iter().zip(&needs).map(|(v, need)| v || *need)));
        let list = GenericListArray::<O>::try_new(field.clone(), OffsetBuffer::new(new_offsets.into()), values, nulls)?;
        let mut columns = activation.columns().to_vec();
        columns[at] = Arc::new(list);
        // A null group that gains the term is a group that is there.
        let groups = activation.nulls().map(|n| arrow::buffer::NullBuffer::from_iter(n.iter().zip(&needs).map(|(v, need)| v || *need)));
        Ok(Some(Arc::new(StructArray::try_new(activation.fields().clone(), columns, groups)?)))
    }

    let Ok(i) = batch.schema().index_of("activation") else { return Ok(None) };
    let Some(activation) = batch.column(i).as_struct_opt() else { return Ok(None) };
    let Some(at) = activation.fields().iter().position(|f| f.name() == "parameters") else { return Ok(None) };
    let list = activation.column(at);
    let classified = if let Some(l) = list.as_list_opt::<i64>() {
        classify(activation, at, l)?
    } else if let Some(l) = list.as_list_opt::<i32>() {
        classify(activation, at, l)?
    } else {
        None
    };
    let Some(classified) = classified else { return Ok(None) };
    let mut columns = batch.columns().to_vec();
    columns[i] = classified;
    Ok(Some(RecordBatch::try_new(batch.schema(), columns)?))
}

fn signal_index_key(entity: &EntityType) -> Option<(&'static str, &'static str)> {
    use mzpeak_prototyping::constants::*;
    match entity {
        EntityType::Spectrum => Some(("spectrum", SPECTRUM_ARRAY_INDEX)),
        EntityType::Chromatogram => Some(("chromatogram", CHROMATOGRAM_ARRAY_INDEX)),
        EntityType::WavelengthSpectrum => Some(("wavelength_spectrum", WAVELENGTH_SPECTRUM_ARRAY_INDEX)),
        EntityType::Provenance | EntityType::Other(_) => None,
    }
}

fn parquet_cv_usage<T: ChunkReader + 'static>(source: T, entry: &FileEntry) -> Result<mzpeak_prototyping::cv_scope::CvUsage> {
    let mut usage = mzpeak_prototyping::cv_scope::CvUsage::default();
    let marked = mzpeak_prototyping::cv_scope::term_marker_leaves(&serde_json::to_value(&entry.column_mapping)?);
    usage.parquet(source, &entry.name, &marked)?;
    Ok(usage)
}

/// A source spectrum's original physical precursor order and uniquely named
/// owners for parents the filter will remove.
struct CollapsingPrecursorParents {
    keys: Vec<Option<u64>>,
    unique_before_collapse: HashMap<Option<u64>, Option<u32>>,
}

struct IonOwnershipRepair {
    column: String,
    by_source: HashMap<u64, CollapsingPrecursorParents>,
}

impl IonOwnershipRepair {
    fn keys(batch: &RecordBatch) -> Result<(UInt64Array, UInt64Array)> {
        let key = |name| batch.column_by_name(name).and_then(to_u64)
            .ok_or_else(|| anyhow!("expected integer {name} in precursor ownership projection"));
        Ok((key("source_index")?, key("precursor_index")?))
    }

    fn plan(precursors: &[u8], ions: &[u8], kept: &Renumber, mapping: &[MetadataColumn]) -> Result<Option<Self>> {
        fn key_projection<T: ChunkReader + 'static>(b: &ParquetRecordBatchReaderBuilder<T>) -> Option<ProjectionMask> {
            Some(ProjectionMask::roots(b.parquet_schema(), [
                b.schema().index_of("source_index").ok()?,
                b.schema().index_of("precursor_index").ok()?,
            ]))
        }
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(precursors))?;
        let Some(keys) = key_projection(&builder) else { return Ok(None) };
        let mut parents: HashMap<u64, Vec<Option<u64>>> = HashMap::new();
        for batch in builder.with_projection(keys).build()? {
            let (sources, parents_in_batch) = Self::keys(&batch?)?;
            for (source, parent) in sources.iter().zip(parents_in_batch.iter()) {
                if let Some(source) = source.filter(|source| kept.contains(*source)) {
                    parents.entry(source).or_default().push(parent);
                }
            }
        }

        let mut by_source = HashMap::new();
        for (source, keys) in parents {
            let becomes_null = |key: &Option<u64>| key.is_none_or(|key| !kept.contains(key));
            if keys.iter().filter(|key| becomes_null(key)).take(2).count() < 2
                || !keys.iter().any(|key| key.is_some_and(|key| !kept.contains(key)))
            {
                continue;
            }
            let mut unique_before_collapse = HashMap::new();
            for (ordinal, key) in keys.iter().copied().enumerate().filter(|(_, key)| becomes_null(key)) {
                // The reader already joins a single originally-null row within
                // its own null-key group. Several such rows remain ambiguous.
                let ordinal = u32::try_from(ordinal).context("precursor selection ordinal exceeds UInt32")?;
                unique_before_collapse.entry(key).and_modify(|old| *old = None).or_insert(Some(ordinal));
            }
            by_source.insert(source, CollapsingPrecursorParents { keys, unique_before_collapse });
        }
        if by_source.is_empty() {
            return Ok(None);
        }

        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(ions))?;
        let Some(keys) = key_projection(&builder) else { return Ok(None) };
        let mut usable = mapping.iter().filter(|column| is_precursor_ordinal_mapping(column))
            .map(|column| column.path[0].as_str())
            .filter(|path| builder.schema().field_with_name(path).is_ok_and(|field| field.data_type() == &DataType::UInt32));
        if let Some(prior) = usable.next() {
            if usable.next().is_some() {
                bail!("selected-ion facet declares more than one usable precursor selection ordinal");
            }
            return Ok(Some(Self { column: prior.to_owned(), by_source }));
        }
        let mut taken: HashSet<String> = builder.schema().fields().iter().map(|f| f.name().clone()).collect();
        taken.extend(mapping.iter().filter_map(|c| c.path.first().cloned()));
        let plan = Self { column: crate::free_id(PRECURSOR_ORDINAL_COLUMN, &mut taken), by_source };
        // Leave historical ambiguous/empty columns alone when no original owner
        // can be proved for an ion that is actually present.
        for batch in builder.with_projection(keys).build()? {
            let (sources, parents) = Self::keys(&batch?)?;
            if sources.iter().zip(parents.iter()).any(|(source, parent)| {
                source.and_then(|source| plan.by_source.get(&source))
                    .and_then(|group| group.unique_before_collapse.get(&parent)).is_some_and(Option::is_some)
            }) {
                return Ok(Some(plan));
            }
        }
        Ok(None)
    }

    fn schema(&self, schema: &Schema) -> Schema {
        let mut fields = schema.fields().to_vec();
        if let Some((position, field)) = schema.column_with_name(&self.column) {
            fields[position] = Arc::new(field.clone().with_nullable(true));
        } else {
            fields.push(Arc::new(Field::new(&self.column, DataType::UInt32, true)));
        }
        Schema::new_with_metadata(fields, schema.metadata().clone())
    }

    fn apply(&self, batch: RecordBatch) -> Result<RecordBatch> {
        let (source, parent) = Self::keys(&batch)?;
        let prior = batch.column_by_name(&self.column)
            .map(|column| column.as_any().downcast_ref::<UInt32Array>().expect("ordinal type inspected"));
        let ordinals: UInt32Array = source.iter().zip(parent.iter()).enumerate().map(|(row, (source, parent))| {
            let hint = prior.filter(|h| h.is_valid(row)).map(|h| h.value(row));
            let Some(group) = source.and_then(|source| self.by_source.get(&source)) else { return hint };
            // Validate while the original keys still distinguish the owners.
            hint.filter(|ordinal| group.keys.get(*ordinal as usize) == Some(&parent))
                .or_else(|| group.unique_before_collapse.get(&parent).copied().flatten())
        }).collect();
        let schema = self.schema(batch.schema().as_ref());
        let index = schema.index_of(&self.column)?;
        let mut columns = batch.columns().to_vec();
        if index == columns.len() {
            columns.push(Arc::new(ordinals));
        } else {
            columns[index] = Arc::new(ordinals);
        }
        Ok(RecordBatch::try_new(Arc::new(schema), columns)?)
    }
}

#[derive(Default)]
struct FooterRepair {
    missing_indexes: bool,
    array_index: Option<KeyValue>,
    migrate_grid: bool,
    repair_faims: bool,
    ion_ownership: Option<IonOwnershipRepair>,
    default_entity_processing: Option<String>,
    /// A spectrum precursors facet with an activation group that states no dissociation method.
    classify_activation: bool,
    open_grid: Option<OpenGridChunk>,
    scale_applied: Cell<bool>,
    source_cv_usage: mzpeak_prototyping::cv_scope::CvUsage,
}

impl FooterRepair {
    fn inspect_reader<T: ChunkReader + 'static>(builder: ParquetRecordBatchReaderBuilder<T>, entry: &FileEntry, allow_legacy_scale: bool, default_processing: Option<&str>) -> Result<Self> {
        let mut repair = Self::inspect(builder.schema(), builder.metadata(), entry)?;
        if matches!((&entry.entity_type, &entry.data_kind), (EntityType::Spectrum, DataKind::Scans)) {
            let paths = builder.parquet_schema().columns().iter()
                .filter(|col| col.path().parts().first().is_some_and(|root| root == "parameters")
                    && matches!(col.name(), "name" | "accession" | "curie"))
                .map(|col| col.path().string()).collect::<Vec<_>>();
            let projection = ProjectionMask::columns(builder.parquet_schema(), paths.iter().map(String::as_str));
            for batch in builder.with_projection(projection).build()? {
                if repair_legacy_faims_params(&batch?)?.is_some() {
                    repair.repair_faims = true;
                    break;
                }
            }
        } else if matches!((&entry.entity_type, &entry.data_kind), (EntityType::Spectrum, DataKind::Precursors)) {
            if builder.schema().column_with_name("activation").is_some() {
                let paths = builder.parquet_schema().columns().iter()
                    .filter(|col| col.path().parts().first().is_some_and(|root| root == "activation"))
                    .map(|col| col.path().string()).collect::<Vec<_>>();
                let projection = ProjectionMask::columns(builder.parquet_schema(), paths.iter().map(String::as_str));
                for batch in builder.with_projection(projection).build()? {
                    if classify_unstated_activation(&batch?)?.is_some() {
                        repair.classify_activation = true;
                        break;
                    }
                }
            }
        } else if entry.data_kind == DataKind::Metadata && matches!(entry.entity_type,
            EntityType::Spectrum | EntityType::Chromatogram | EntityType::WavelengthSpectrum)
        {
            // Only read the reference column. Already conforming metadata keeps all its member bytes.
            if let (Some(default), Some((index, _))) =
                (default_processing, builder.schema().column_with_name("data_processing_id"))
            {
                let mask = ProjectionMask::roots(builder.parquet_schema(), [index]);
                for batch in builder.with_projection(mask).build()? {
                    if mzpeak_prototyping::writer::omit_default_entity_processing(&batch?, default)?.is_some() {
                        repair.default_entity_processing = Some(default.to_owned());
                        break;
                    }
                }
            }
        } else if matches!(entry.data_kind, DataKind::Peaks | DataKind::DataArray) {
            if let Some((_, key)) = signal_index_key(&entry.entity_type) {
                if let Some(index) = axis_index(builder.metadata(), key)? {
                    if index["prefix"] == "chunk" {
                        let (alias, open_grid) = check_chunk_coordinates(builder, &index, allow_legacy_scale)?;
                        repair.migrate_grid |= alias;
                        repair.open_grid = open_grid;
                    }
                }
            }
        }
        Ok(repair)
    }

    fn inspect(schema: &SchemaRef, footer: &ParquetMetaData, entry: &FileEntry) -> Result<Self> {
        let missing_indexes = footer.row_groups().iter().filter(|group| group.num_rows() > 0)
            .flat_map(|group| group.columns()).any(|column| {
                column.statistics().is_none() || column.column_index_offset().is_none()
                    || column.offset_index_offset().is_none()
            });
        let mut migrate_grid = false;
        for kv in footer.file_metadata().key_value_metadata().into_iter().flatten() {
            let Some(value) = kv.value.as_deref().filter(|v| v.contains("MS:999900")) else { continue };
            if legacy_grid_alias(value).is_some() {
                migrate_grid = true;
            } else if let Ok(mut json) = serde_json::from_str(value) {
                validate_grid_json(&json)?;
                migrate_grid |= migrate_grid_json(&mut json);
            }
        }
        if !matches!(entry.data_kind, DataKind::Peaks | DataKind::DataArray) {
            return Ok(Self { missing_indexes, migrate_grid, ..Self::default() });
        }
        let Some((entity, key)) = signal_index_key(&entry.entity_type) else {
            return Ok(Self { missing_indexes, migrate_grid, ..Self::default() });
        };
        let mut index = axis_index(footer, key)?
            .ok_or_else(|| anyhow!("missing {key}; reconvert the source to create the signal array index"))?;
        validate_grid_json(&index)?;
        let array_changed = migrate_grid_json(&mut index);
        migrate_grid |= array_changed;
        let prefix = index["prefix"].as_str().filter(|p| matches!(*p, "point" | "chunk"))
            .ok_or_else(|| anyhow!("invalid signal layout prefix; reconvert the source"))?.to_owned();
        let index_name = format!("{entity}_index");
        let index_path = format!("{prefix}.{index_name}");
        let (_, root) = schema.column_with_name(&prefix).ok_or_else(|| anyhow!("missing signal root {prefix}"))?;
        let DataType::Struct(fields) = root.data_type() else { bail!("signal root {prefix} is not a struct") };
        if !fields.first().is_some_and(|field| field.name() == &index_name && field.data_type() == &DataType::UInt64) {
            bail!("{index_path} must be the first child and have type UInt64; reconvert the source");
        }
        let entries = index["entries"].as_array_mut().ok_or_else(|| anyhow!("{key} has no entries list"))?;
        let found = entries.iter().filter(|entry| entry["path"] == index_path).count();
        if found > 1 {
            bail!("{key} contains duplicate entries for {index_path}");
        }
        let shift_ranks = entries.iter().any(|entry| entry["path"] != index_path && entry["sorting_rank"] == 0);
        let mut updated = shift_ranks || found == 0 || array_changed;
        for value in entries.iter_mut() {
            if value["path"] == index_path {
                for (field, wanted) in [
                    ("buffer_format", serde_json::json!("index")),
                    ("array_type", serde_json::json!("MS:1003870")),
                    ("data_type", serde_json::json!("MS:1000522")),
                    ("sorting_rank", serde_json::json!(0)),
                ] {
                    if value[field] != wanted {
                        value[field] = wanted;
                        updated = true;
                    }
                }
            } else if shift_ranks {
                if let Some(rank) = value["sorting_rank"].as_u64() {
                    value["sorting_rank"] = serde_json::json!(rank.checked_add(1)
                        .ok_or_else(|| anyhow!("sorting rank overflows in {key}"))?);
                }
            }
        }
        if found == 0 {
            entries.insert(0, serde_json::json!({
                "path": index_path, "array_type": "MS:1003870", "array_name": "index array",
                "context": entity, "data_type": "MS:1000522", "buffer_format": "index",
                "buffer_priority": "primary", "sorting_rank": 0,
            }));
        }
        let array_index = if updated { Some(KeyValue::new(key.to_string(), serde_json::to_string(&index)?)) } else { None };
        Ok(Self { missing_indexes, array_index, migrate_grid, ..Self::default() })
    }

    fn needed(&self) -> bool {
        self.missing_indexes || self.array_index.is_some() || self.migrate_grid || self.repair_faims
            || self.classify_activation || self.open_grid.is_some() || self.default_entity_processing.is_some()
    }

    fn copy_or_repair(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        if self.needed() {
            reencode(bytes, |batch| Ok(Some(batch.clone())), CountMode::Preserve, self, || {})
        } else {
            Ok(bytes.to_vec())
        }
    }
}

/// Only the archive's originating conversion can establish the legacy writer convention.
fn historical_scale_writer(index: &serde_json::Value) -> bool {
    let meta = &index["metadata"];
    mzpeak_prototyping::grid::legacy_square_root_producer(
        meta.get("run"), meta.get("data_processing_method_list"), meta.get("software_list"),
    )
}

struct OpenGridChunk {
    grid: String,
    start: String,
    end: String,
    codec: String,
}

struct GridEndpoints {
    start: f64,
    end: f64,
    scale: Option<f64>,
}

impl OpenGridChunk {
    fn find(index: &serde_json::Value, grids: &[String], start: &str, end: &str, codec: &str) -> Result<Option<Self>> {
        let entries = index["entries"].as_array().into_iter().flatten();
        // Only the m/z coordinate of the chunk itself has delta-coded indices and these bounds.
        let mut main = entries.filter(|entry| entry["array_type"] == "MS:1000514"
            && entry["buffer_format"] == "chunk_transform"
            && entry["transform"] == "MS:1003826"
            && entry["buffer_priority"] == "primary")
            .filter_map(|entry| entry["path"].as_str()?.strip_prefix("chunk."))
            .filter(|path| grids.iter().any(|grid| grid == path));
        let Some(grid) = main.next() else { return Ok(None) };
        if main.next().is_some() {
            bail!("multiple primary m/z grids in one facet");
        }
        Ok(Some(Self { grid: grid.into(), start: start.into(), end: end.into(), codec: codec.into() }))
    }

    fn endpoints(&self, chunk: &StructArray, allow: bool) -> Result<Vec<Option<GridEndpoints>>> {
        use arrow::array::AsArray;
        use arrow::datatypes::UInt32Type;
        use mzpeak_prototyping::grid::{GridEncoding, GridModelLike, LinearGrid, SquareRootLinearGrid, grid_bound_agrees, legacy_square_root_scale};

        let grid = chunk.column_by_name(&self.grid).and_then(|x| x.as_struct_opt())
            .ok_or_else(|| anyhow!("missing declared primary grid {}", self.grid))?;
        let (Some(kind), Some(params), Some(indices), Some(codec), Some(start), Some(end)) = (
            grid.column_by_name("grid_type"), grid.column_by_name("parameters"), grid.column_by_name("indices"),
            chunk.column_by_name(&self.codec), float_child(chunk, &self.start), float_child(chunk, &self.end),
        ) else { bail!("incomplete primary grid {}", self.grid) };
        let curies = |column| AnyCURIEArray::try_from(column)
            .map_err(|_| anyhow!("invalid primary grid codec or model discriminator"));
        let kind = curies(kind)?;
        let codec = curies(codec)?;
        let row_values = |col: &ArrayRef, row| col.as_list_opt::<i32>().filter(|a| a.is_valid(row)).map(|a| a.value(row))
            .or_else(|| col.as_list_opt::<i64>().filter(|a| a.is_valid(row)).map(|a| a.value(row)));
        let bound_width = |name| {
            let ty = chunk.column_by_name(name).expect("validated grid bound").data_type();
            match ty {
                DataType::Dictionary(_, value) => value.as_ref() == &DataType::Float32,
                _ => ty == &DataType::Float32,
            }
        };
        let as_width = |v: f64, f32_width| if f32_width { (v as f32) as f64 } else { v };
        let (start_f32, end_f32) = (bound_width(&self.start), bound_width(&self.end));
        (0..chunk.len()).map(|row| {
            let Some(model_type) = kind.value(row) else { return Ok(None) };
            if grid.is_null(row) || !matches!(model_type, LinearGrid::ACCESSION | SquareRootLinearGrid::ACCESSION)
                || codec.value(row) != Some(mzdata::curie!(MS:1003826)) {
                return Ok(None);
            }
            let params = row_values(params, row).ok_or_else(|| anyhow!("missing open grid parameters"))?;
            let params = params.as_any().downcast_ref::<Float64Array>().filter(|a| a.null_count() == 0)
                .ok_or_else(|| anyhow!("invalid open grid coefficient type"))?;
            let params = params.values().as_ref();
            if !matches!(params, [a, b] if a.is_finite() && b.is_finite())
                && !matches!(params, [a, b, scale] if a.is_finite() && b.is_finite() && scale.is_finite() && *scale > 0.0)
            {
                bail!("invalid open grid coefficients");
            }
            let mut model = GridEncoding::from_parameters(model_type, params)
                .ok_or_else(|| anyhow!("invalid open grid model"))?;
            let indices = row_values(indices, row).ok_or_else(|| anyhow!("missing square-root grid indices"))?;
            if !matches!(indices.data_type(), DataType::UInt8 | DataType::UInt16 | DataType::UInt32)
                || indices.is_empty() || indices.null_count() != 0
            {
                bail!("invalid open grid indices");
            }
            let indices = arrow::compute::cast(&indices, &DataType::UInt32)?;
            let indices = indices.as_primitive::<UInt32Type>();
            let first = indices.value(0);
            let last = indices.values().iter().try_fold(0u32, |sum, x| sum.checked_add(*x))
                .ok_or_else(|| anyhow!("open grid delta indices overflow"))?;
            let (start, end) = match (start.is_valid(row), end.is_valid(row)) {
                (true, true) => (start.value(row), end.value(row)),
                _ => bail!("missing open grid bounds"),
            };
            let mut scale = None;
            if !grid_bound_agrees(model.from_index(first), start)
                || !grid_bound_agrees(model.from_index(last), end)
            {
                scale = (allow && model_type == SquareRootLinearGrid::ACCESSION)
                    .then(|| legacy_square_root_scale(params, first, last, start, end))
                    .flatten();
                let Some(recovered) = scale else {
                    bail!("{} m/z grid disagrees with chunk bounds; reconvert the source",
                        if model_type == SquareRootLinearGrid::ACCESSION { "square-root" } else { "linear" });
                };
                model = SquareRootLinearGrid::new(params[0], params[1], recovered).into();
            }
            let decoded_start = as_width(model.from_index(first), start_f32);
            let decoded_end = as_width(model.from_index(last), end_f32);
            if scale.is_some() || decoded_start != start || decoded_end != end {
                return Ok(Some(GridEndpoints { start: decoded_start, end: decoded_end, scale }));
            }
            Ok(None)
        }).collect()
    }

    fn repair(&self, batch: &RecordBatch) -> Result<Option<(RecordBatch, bool)>> {
        use arrow::array::{AsArray, Float64Builder, GenericListArray, GenericListBuilder, OffsetSizeTrait};

        fn add_scales<O: OffsetSizeTrait>(
            list: &GenericListArray<O>, field: Arc<Field>, scales: &[Option<f64>],
        ) -> ArrayRef {
            let mut builder = GenericListBuilder::<O, Float64Builder>::new(Float64Builder::new()).with_field(field);
            for (row, scale) in scales.iter().enumerate() {
                if list.is_null(row) {
                    builder.append(false);
                    continue;
                }
                let params = list.value(row);
                for value in params.as_primitive::<arrow::datatypes::Float64Type>().iter() {
                    builder.values().append_option(value);
                }
                if let Some(scale) = scale {
                    builder.values().append_value(*scale);
                }
                builder.append(true);
            }
            Arc::new(builder.finish())
        }

        let root = batch.schema().index_of("chunk")?;
        let chunk = batch.column(root).as_struct();
        let endpoints = self.endpoints(chunk, true)?;
        if endpoints.iter().all(Option::is_none) {
            return Ok(None);
        }
        let mut children = chunk.columns().to_vec();
        for (name, endpoint) in [(&self.start, true), (&self.end, false)] {
            let col = chunk.fields().iter().position(|f| f.name() == name).unwrap();
            let bounds = float_child(chunk, name).ok_or_else(|| anyhow!("unsupported open grid bound type"))?;
            let updated = Float64Array::from_iter(bounds.iter().zip(&endpoints).map(|(old, exact)| {
                exact.as_ref().map(|new| if endpoint { new.start } else { new.end }).or(old)
            }));
            children[col] = arrow::compute::cast(&updated, children[col].data_type())?;
        }
        let scales: Vec<_> = endpoints.iter().map(|row| row.as_ref().and_then(|row| row.scale)).collect();
        let recovered_scale = scales.iter().any(Option::is_some);
        if recovered_scale {
            let grid_index = chunk.fields().iter().position(|f| f.name() == &self.grid).unwrap();
            let grid = chunk.column(grid_index).as_struct();
            let param_index = grid.fields().iter().position(|f| f.name() == "parameters").unwrap();
            let param_list = grid.column(param_index);
            let updated_params = match param_list.data_type() {
                DataType::List(field) => add_scales(param_list.as_list::<i32>(), field.clone(), &scales),
                DataType::LargeList(field) => add_scales(param_list.as_list::<i64>(), field.clone(), &scales),
                _ => bail!("unsupported square-root grid coefficient list type"),
            };
            let mut inner = grid.columns().to_vec();
            inner[param_index] = updated_params;
            children[grid_index] = Arc::new(StructArray::try_new(grid.fields().clone(), inner, grid.nulls().cloned())?);
        }
        let mut columns = batch.columns().to_vec();
        columns[root] = Arc::new(StructArray::try_new(chunk.fields().clone(), children, chunk.nulls().cloned())?);
        Ok(Some((RecordBatch::try_new(batch.schema(), columns)?, recovered_scale)))
    }
}

/// Validate bounds in output order. Grid endpoints are redundant; basic and delta starts are anchors.
fn check_chunk_coordinates<T: ChunkReader + 'static>(
    builder: ParquetRecordBatchReaderBuilder<T>,
    index: &serde_json::Value,
    allow_legacy_scale: bool,
) -> Result<(bool, Option<OpenGridChunk>)> {
    let child = |role: &str| -> Result<&str> {
        let mut names = index["entries"].as_array().into_iter().flatten()
            .filter(|entry| entry["buffer_format"] == role)
            .filter_map(|entry| entry["path"].as_str()?.strip_prefix("chunk."));
        let name = names.next().ok_or_else(|| anyhow!("missing {role} column in the signal array index; reconvert the source"))?;
        if names.next().is_some() {
            bail!("multiple {role} columns in a single chunked facet; reconvert the source");
        }
        Ok(name)
    };
    let (start, end, codec) = (child("chunk_start")?, child("chunk_end")?, child("chunk_encoding")?);
    let values = child("chunk_values")?;
    let (_, root) = builder.schema().column_with_name("chunk").ok_or_else(|| anyhow!("missing chunk root"))?;
    let DataType::Struct(fields) = root.data_type() else { bail!("chunk root is not a struct") };
    if !fields.iter().any(|field| field.name() == values) {
        bail!("missing chunk value column {values}; reconvert the source");
    }
    let entity_index = fields.first().ok_or_else(|| anyhow!("no entity index in chunk schema"))?.name().clone();
    let grids: Vec<String> = fields.iter().filter(|field| matches!(field.data_type(), DataType::Struct(nested)
        if nested.iter().any(|child| child.name() == "grid_type"))).map(|f| f.name().clone()).collect();
    let open_grid = OpenGridChunk::find(index, &grids, start, end, codec)?;
    let mut paths = vec![format!("chunk.{entity_index}"), format!("chunk.{start}"), format!("chunk.{end}"), format!("chunk.{codec}")];
    paths.extend(grids.iter().flat_map(|grid| [format!("chunk.{grid}.grid_type"), format!("chunk.{grid}.parameters")]));
    if let Some(open_grid) = &open_grid {
        paths.push(format!("chunk.{}.indices", open_grid.grid));
    }
    let projection = ProjectionMask::columns(builder.parquet_schema(), paths.iter().map(String::as_str));

    let mut previous: Option<(u64, f64)> = None;
    let mut migrate_grid = false;
    let mut normalize = false;
    for batch in builder.with_projection(projection).build()? {
        let batch = batch?;
        let chunk = struct_col(&batch, "chunk").ok_or_else(|| anyhow!("missing chunk columns"))?;
        let keys = u64_child(chunk, &entity_index).ok_or_else(|| anyhow!("missing chunk entity index"))?;
        let (first, last, encoding) = (float_child(chunk, start), float_child(chunk, end), chunk.column_by_name(codec));
        let (Some(first), Some(last), Some(encoding)) = (first, last, encoding) else {
            bail!("missing or unsupported chunk bounds/encoding columns; reconvert the source");
        };
        if encoding.null_count() > 0 {
            bail!("null chunk codec; reconvert the source to regenerate the chunk rows");
        }
        let endpoints = open_grid.as_ref().map(|grid| grid.endpoints(chunk, allow_legacy_scale)).transpose()?;
        for (row, (index, (lo, hi))) in keys.iter().zip(first.iter().zip(last.iter())).enumerate() {
            let (Some(index), Some(lo), Some(hi)) = (index, lo, hi) else {
                bail!("null chunk index or bounds; reconvert the source to regenerate the chunk rows");
            };
            let (lo, hi) = match endpoints.as_ref().and_then(|rows| rows[row].as_ref()) {
                Some(bound) => { normalize = true; (bound.start, bound.end) }
                None => (lo, hi),
            };
            if !lo.is_finite() || !hi.is_finite() || lo > hi || previous.is_some_and(|(old, max)| {
                old > index || (old == index && max > lo)
            }) {
                bail!("invalid or overlapping chunk bounds; reconvert the source to regenerate the chunk rows");
            }
            previous = Some((index, hi));
        }
        for name in &grids {
            let Some(grid) = chunk.column_by_name(name).and_then(|array| array.as_any().downcast_ref::<StructArray>()) else { continue };
            let Some(kind) = grid.column_by_name("grid_type") else { continue };
            let physical = kind.data_type();
            if !matches!(physical, DataType::Utf8 | DataType::LargeUtf8) {
                bail!("unsupported grid_type representation {physical}; reconvert the source before rewriting");
            }
            let curies = AnyCURIEArray::try_from(kind).map_err(|e| anyhow!("unsupported grid_type representation: {e:?}"))?;
            for row in (0..kind.len()).filter(|&row| grid.is_valid(row)) {
                let Some(curie) = curies.value(row) else { continue };
                let n = if curie == mzpeak_prototyping::grid::TimsTofMzGrid2::LEGACY_ACCESSION { 7 }
                    else if curie == mzpeak_prototyping::grid::TimsTofTimsLinearGrid2::LEGACY_ACCESSION { 4 }
                    else { continue };
                if n == 7 {
                    let codec = match encoding.data_type() {
                        DataType::Utf8 | DataType::LargeUtf8 => AnyCURIEArray::try_from(encoding).ok(),
                        _ => None,
                    };
                    if codec.and_then(|values| values.value(row)) != Some(mzdata::curie!(MS:1003826)) {
                        bail!("legacy Bruker m/z grid {curie} has an incompatible chunk codec; reconvert from the source .d");
                    }
                }
                let parameters = grid.column_by_name("parameters").and_then(|values| {
                    use arrow::array::AsArray;
                    values.as_list_opt::<i64>().and_then(|list| list.is_valid(row).then(|| list.value(row)))
                        .or_else(|| values.as_list_opt::<i32>().and_then(|list| list.is_valid(row).then(|| list.value(row))))
                }).and_then(|values| lossless(Some(&values), DataType::is_floating, &DataType::Float64));
                let usable = parameters.and_then(|values| {
                    let values = values.as_any().downcast_ref::<Float64Array>()?;
                    Some(values.len() == n && values.iter().all(|v| v.is_some_and(f64::is_finite)))
                });
                if usable != Some(true) {
                    bail!("legacy Bruker grid {curie} has invalid coefficients; reconvert from the source .d");
                }
                migrate_grid = true;
            }
        }
    }
    Ok((migrate_grid, open_grid.filter(|_| normalize)))
}

/// Find an array by CV accession and buffer role in the Parquet footer, independent of its name.
fn axis_index(footer: &ParquetMetaData, key: &str) -> Result<Option<serde_json::Value>> {
    footer.file_metadata().key_value_metadata().into_iter().flatten()
        .find(|kv| kv.key == key).and_then(|kv| kv.value.as_deref())
        .map(|json| serde_json::from_str(json).with_context(|| format!("reading {key}")))
        .transpose()
}

fn axis_buffer<'a>(index: &'a serde_json::Value, field: &str, accession: &str, role: &str) -> Option<(&'a str, Option<&'a str>)> {
    index["entries"].as_array()?.iter().find_map(|entry| {
        if entry["array_type"] != accession || entry["buffer_format"] != role {
            return None;
        }
        let (root, child) = entry["path"].as_str()?.split_once('.')?;
        (root == field).then(|| (child, entry["unit"].as_str()))
    })
}

struct ChromTimeAxis {
    point: Option<String>,
    bounds: Option<(String, String)>,
    intensity: String,
    scale: Option<f64>,
}

impl ChromTimeAxis {
    fn from_facet<T: ChunkReader + 'static>(facet: &ParquetRecordBatchReaderBuilder<T>, field: &str) -> Result<Self> {
        const INDEX: &str = mzpeak_prototyping::constants::CHROMATOGRAM_ARRAY_INDEX;
        let Some(index) = axis_index(facet.metadata(), INDEX)? else {
            // Prior archives without the footer used the conventional column names.
            return Ok(Self {
                point: Some("time".into()),
                bounds: Some(("time_chunk_start".into(), "time_chunk_end".into())),
                intensity: "intensity".into(),
                scale: None,
            });
        };
        let time = |role| axis_buffer(&index, field, "MS:1000595", role);
        let point = time("point");
        let bounds = time("chunk_start").zip(time("chunk_end"));
        Ok(Self {
            point: point.map(|(name, _)| name.into()),
            bounds: bounds.map(|((start, _), (end, _))| (start.into(), end.into())),
            intensity: axis_buffer(&index, field, "MS:1000515", "chunk_secondary")
                .map_or_else(|| "intensity".into(), |(name, _)| name.into()),
            scale: point.or_else(|| bounds.map(|(start, _)| start)).and_then(|(_, unit)| unit).map(minutes_scale),
        })
    }

    fn mask(&self, data: &StructArray, (lo, hi): (f64, f64)) -> Option<BooleanArray> {
        let scale = |name| self.scale.unwrap_or_else(|| {
            let DataType::Struct(fields) = data.data_type() else { return 1.0 };
            fields.iter().find(|f| f.name() == name).and_then(|f| f.metadata().get("unit"))
                .map_or(1.0, |unit| minutes_scale(unit))
        });
        if let Some((name, axis)) = self.point.as_deref().and_then(|name| Some((name, float_child(data, name)?))) {
            let k = scale(name);
            return Some(axis.iter().map(|t| Some(t.is_some_and(|t| t >= lo * k && t <= hi * k))).collect());
        }
        let (start, end) = self.bounds.as_ref()?;
        let k = scale(start.as_str());
        let (start, end) = (float_child(data, start)?, float_child(data, end)?);
        Some(start.iter().zip(end.iter()).map(|(start, end)| {
            Some(start.zip(end).is_some_and(|(start, end)| end >= lo * k && start <= hi * k))
        }).collect())
    }
}

fn minutes_scale(unit: &str) -> f64 {
    match unit {
        "UO:0000010" => 60.0,
        "UO:0000028" => 60_000.0,
        "UO:0000032" => 1.0 / 60.0,
        _ => 1.0,
    }
}

/// The same mask as the output pass, expanded to one flag per chromatogram point for auxiliary arrays.
fn chromatogram_kept_points(bytes: &[u8], rt: (f64, f64)) -> Result<Option<HashMap<u64, Vec<bool>>>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    let field = struct_with_child(bytes, "chromatogram_index")?
        .ok_or_else(|| anyhow!("chromatogram signal has no chromatogram_index struct"))?;
    let axis = ChromTimeAxis::from_facet(&builder, &field)?;
    let mut kept: HashMap<u64, Vec<bool>> = HashMap::new();
    for batch in builder.build()? {
        let batch = batch?;
        let data = struct_col(&batch, &field).ok_or_else(|| anyhow!("expected {field} struct column"))?;
        let idx = u64_child(data, "chromatogram_index").ok_or_else(|| anyhow!("chromatogram_index is not an integer column"))?;
        let Some(mask) = axis.mask(data, rt) else {
            log::warn!("chromatogram signal has no time axis; copying its points");
            return Ok(None);
        };
        for (row, keep) in mask.values().iter().enumerate() {
            let n = intensity_row_len(data, &axis.intensity, row) as usize;
            kept.entry(idx.value(row)).or_default().extend(std::iter::repeat_n(keep, n));
        }
    }
    Ok(Some(kept))
}

fn kept_count(points: &[bool]) -> u64 {
    points.iter().filter(|&&keep| keep).count() as u64
}

/// Rebuild `chromatograms_metadata` for the points `kept` ([`chromatogram_kept_points`]): each
/// chromatogram's point count — the top-level `number_of_data_points` of the flat layout, or the
/// pre-0.7 nested `chromatogram.MS_1003060_number_of_data_points` child — and, in the flat layout,
/// its `auxiliary_arrays` cut to the same points.
fn refresh_chrom_point_counts(
    batch: &RecordBatch,
    kept: &HashMap<u64, Vec<bool>>,
) -> Result<RecordBatch> {
    // Built in the column's own type: a UInt64 array under another integer type failed the re-encode.
    // The cast refuses a count that does not fit rather than writing a null.
    let recount = |idx: &UInt64Array, like: &DataType| -> Result<ArrayRef> {
        let arr: ArrayRef = Arc::new(
            (0..idx.len()).map(|r| Some(kept.get(&idx.value(r)).map_or(0, |p| kept_count(p)))).collect::<UInt64Array>(),
        );
        let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
        Ok(arrow::compute::cast_with_options(&arr, like, &opts)?)
    };
    let mut cols: Vec<ArrayRef> = batch.columns().to_vec();
    if let (Ok(pos), Some(idx)) =
        (batch.schema().index_of("number_of_data_points"), batch.column_by_name("index").and_then(to_u64))
    {
        cols[pos] = recount(&idx, batch.column(pos).data_type())?;
        if let Ok(aux) = batch.schema().index_of("auxiliary_arrays") {
            cols[aux] = cut_auxiliary_arrays(&cols[aux], &idx, kept)?;
        }
        return Ok(RecordBatch::try_new(batch.schema(), cols)?);
    }
    let field_name = "chromatogram";
    let Some(col_idx) = batch.schema().index_of(field_name).ok() else {
        return Ok(batch.clone());
    };
    let s = batch
        .column(col_idx)
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| anyhow!("chromatogram column is not a struct"))?;
    let idx = u64_child(s, "index").ok_or_else(|| anyhow!("chromatogram.index missing"))?;
    let child = "MS_1003060_number_of_data_points";
    let Some((child_pos, _)) = s.fields().iter().enumerate().find(|(_, f)| f.name() == child) else {
        return Ok(batch.clone());
    };
    cols[col_idx] = Arc::new(replace_struct_child(s, child_pos, recount(idx, s.column(child_pos).data_type())?)?);
    Ok(RecordBatch::try_new(batch.schema(), cols)?)
}

/// Cut each chromatogram's auxiliary arrays to its kept points. An auxiliary array is a value array
/// the data facet has no column for (a Bruker device trace's pressure, a solvent percentage), one
/// value per point in stored order, so the data facet's row mask applies to it value by value. One
/// that cannot be cut that way — an encoded buffer, a variable-width type, or not one value per
/// point — stops the filter: kept whole, its values would pair with the wrong times.
fn cut_auxiliary_arrays(
    col: &ArrayRef,
    index: &UInt64Array,
    kept: &HashMap<u64, Vec<bool>>,
) -> Result<ArrayRef> {
    // Normalize both list levels internally, then restore their original Arrow offset widths.
    fn large_list_type(data_type: &DataType) -> DataType {
        let field = |f: &Arc<Field>| Arc::new(f.as_ref().clone().with_data_type(large_list_type(f.data_type())));
        match data_type {
            DataType::List(item) | DataType::LargeList(item) => DataType::LargeList(field(item)),
            DataType::Struct(fields) => DataType::Struct(fields.iter().map(field).collect()),
            other => other.clone(),
        }
    }
    let storage = large_list_type(col.data_type());
    if &storage == col.data_type() {
        return cut_large_auxiliary_arrays(col, index, kept);
    }
    let large = arrow::compute::cast(col, &storage)?;
    let cut = cut_large_auxiliary_arrays(&large, index, kept)?;
    Ok(arrow::compute::cast(&cut, col.data_type())?)
}

fn cut_large_auxiliary_arrays(
    col: &ArrayRef,
    index: &UInt64Array,
    kept: &HashMap<u64, Vec<bool>>,
) -> Result<ArrayRef> {
    let lists = col
        .as_any()
        .downcast_ref::<LargeListArray>()
        .ok_or_else(|| anyhow!("auxiliary_arrays is {}, not a large list", col.data_type()))?;
    let offsets = lists.value_offsets();
    let first = offsets[0];
    let items_ref = lists.values().slice(first as usize, (offsets[lists.len()] - first) as usize);
    let items = items_ref
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| anyhow!("auxiliary_arrays items are not structs"))?;
    let (Some(data), Some(data_type), Some(compression)) =
        (items.column_by_name("data"), items.column_by_name("data_type"), items.column_by_name("compression"))
    else {
        bail!("auxiliary_arrays items lack data, data_type or compression");
    };
    let data = data
        .as_any()
        .downcast_ref::<LargeListArray>()
        .ok_or_else(|| anyhow!("auxiliary array data is {}, not a large list", data.data_type()))?;
    let bytes = data
        .values()
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| anyhow!("auxiliary array data holds {}, not bytes", data.values().data_type()))?;
    let data_type = AnyCURIEArray::try_from(data_type).map_err(|_| anyhow!("auxiliary array data_type is not a CURIE"))?;
    let compression = AnyCURIEArray::try_from(compression).map_err(|_| anyhow!("auxiliary array compression is not a CURIE"))?;
    let DataType::LargeList(item) = data.data_type() else { unreachable!("downcast to a large list") };
    let mut cut = LargeListBuilder::new(UInt8Builder::new()).with_field(item.clone());
    let window = data.value_offsets();
    for row in 0..lists.len() {
        let chromatogram = index.value(row);
        let points = kept.get(&chromatogram).map_or(&[][..], Vec::as_slice);
        for e in (offsets[row] - first) as usize..(offsets[row + 1] - first) as usize {
            if data.is_null(e) {
                cut.append_null();
                continue;
            }
            let values = &bytes.values()[window[e] as usize..window[e + 1] as usize];
            if points.iter().all(|keep| *keep) {
                cut.values().append_slice(values);
                cut.append(true);
                continue;
            }
            let width = match data_type.value(e) {
                Some(t) if t == mzdata::curie!(MS:1000521) || t == mzdata::curie!(MS:1000519) => 4, // 32-bit float, integer
                Some(t) if t == mzdata::curie!(MS:1000523) || t == mzdata::curie!(MS:1000522) => 8, // 64-bit float, integer
                _ => 0,
            };
            if width == 0 || compression.value(e) != Some(mzdata::curie!(MS:1000576)) || values.len() != points.len() * width {
                bail!(
                    "chromatogram {chromatogram}: an auxiliary array ({} bytes, type {:?}, compression {:?}) is not \
                     one plain value per point of its {} points, so --rt cannot cut it with the times",
                    values.len(),
                    data_type.value(e),
                    compression.value(e),
                    points.len()
                );
            }
            for (value, keep) in values.chunks_exact(width).zip(points) {
                if *keep {
                    cut.values().append_slice(value);
                }
            }
            cut.append(true);
        }
    }
    let pos = items.fields().iter().position(|f| f.name() == "data").unwrap();
    let items = replace_struct_child(items, pos, Arc::new(cut.finish()))?;
    let DataType::LargeList(field) = lists.data_type() else { unreachable!("downcast to a large list") };
    let offsets = OffsetBuffer::new(offsets.iter().map(|o| o - first).collect::<Vec<i64>>().into());
    Ok(Arc::new(LargeListArray::try_new(field.clone(), offsets, Arc::new(items), lists.nulls().cloned())?))
}

/// Return a new StructArray with child `pos` replaced (same fields, nulls).
fn replace_struct_child(s: &StructArray, pos: usize, new_child: ArrayRef) -> Result<StructArray> {
    let fields = match s.data_type() {
        DataType::Struct(f) => f.clone(),
        _ => bail!("not a struct"),
    };
    let mut arrays: Vec<ArrayRef> = (0..s.num_columns()).map(|i| s.column(i).clone()).collect();
    arrays[pos] = new_child;
    let pairs: Vec<(Arc<Field>, ArrayRef)> = fields.iter().cloned().zip(arrays).collect();
    Ok(StructArray::try_new(
        fields,
        pairs.into_iter().map(|(_, a)| a).collect(),
        s.nulls().cloned(),
    )?)
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// Encodings, index, helpers
// ══════════════════════════════════════════════════════════════════════════════════════════════

/// Encode every column as the source facet did: its dictionary on or off as it was, and the value
/// encoding it used (BYTE_STREAM_SPLIT, DELTA_*) as the column's explicit one — whatever lane wrote
/// the source, the filtered facet keeps its encodings. Parquet's dictionary is on by default and
/// takes precedence over a column encoding, so the former fixed rules here (DELTA on `*_index`,
/// BYTE_STREAM_SPLIT on direct `tof`/`intensity` leaves) were only the fallback: every filtered
/// column shipped dictionary-encoded, and once the byte cap split a facet into row groups each
/// group paid for its own dictionary. The 2485 peak facet, all spectra kept, came out 16.8 %
/// larger than the converter wrote it in one 178 MiB group and 20.0 % larger in 11 byte-capped
/// ones; following the source's encodings in parquet's default layout it was 1.5 % larger (laid
/// out as the source, at this lane's zstd level, it is 4.2 %: see [`apply_layout`]).
///
/// The one column group not followed: a chunk's float bounds (`*_chunk_start` / `*_chunk_end`)
/// where the source holds them dictionary-encoded, as archives written by 0.16.0 or earlier do.
/// They are nearly all distinct, so the dictionary is the values over again, and every row group
/// the byte cap makes pays its own: followed, the corpus Lumos peak facet (1 → 4 groups) grew by
/// 1.19 %; re-encoded the converter's way (byte-stream split, dictionary off, as the vendored
/// writer has written them since 0.17.0) it is 0.98 % smaller than the source (owner decision D16,
/// 2026-10-01). Bounds already byte-stream split, or plain without a dictionary
/// (`--grid-encoding plain`), are followed as before.
fn apply_encodings(
    mut props: parquet::file::properties::WriterPropertiesBuilder,
    source: &ParquetMetaData,
) -> parquet::file::properties::WriterPropertiesBuilder {
    for (i, column) in source.file_metadata().schema_descr().columns().iter().enumerate() {
        let used: Vec<Encoding> = source.row_groups().iter().flat_map(|rg| rg.column(i).encodings()).collect();
        if used.is_empty() {
            continue; // no row group: nothing to follow, parquet's defaults
        }
        let path = column.path().clone();
        let dictionary = used.iter().any(|e| matches!(e, Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY));
        if dictionary && is_float_chunk_bound(column) {
            props = props.set_column_dictionary_enabled(path.clone(), false).set_column_encoding(path, Encoding::BYTE_STREAM_SPLIT);
            continue;
        }
        props = props.set_column_dictionary_enabled(path.clone(), dictionary);
        let value = [
            Encoding::BYTE_STREAM_SPLIT,
            Encoding::DELTA_BINARY_PACKED,
            Encoding::DELTA_LENGTH_BYTE_ARRAY,
            Encoding::DELTA_BYTE_ARRAY,
        ]
        .into_iter()
        .find(|e| used.contains(e));
        if let Some(encoding) = value {
            props = props.set_column_encoding(path, encoding);
        }
    }
    props
}

/// A chunk facet's float bound column (`<axis>_chunk_start` / `<axis>_chunk_end` of a 32- or
/// 64-bit float axis): the columns the converter byte-stream-splits with the dictionary off.
fn is_float_chunk_bound(column: &parquet::schema::types::ColumnDescriptor) -> bool {
    let name = column.path().string();
    (name.ends_with("_chunk_start") || name.ends_with("_chunk_end"))
        && matches!(column.physical_type(), parquet::basic::Type::DOUBLE | parquet::basic::Type::FLOAT)
}

/// Lay the facet out as the converter writes it. From the source's footer: its sorting columns,
/// and a bloom filter on each column that had one (no converter facet has one: the vendored writer
/// names the index column by a dotted string, which parquet takes as a single path segment). The
/// Parquet format version is the writer's ([`mzpeak_prototyping::writer::DATA_PAGE_WRITER_VERSION`],
/// format 1.0 since the size policy), not the source's: an archive written through 0.19.x (format
/// 2.0) is re-laid out like a new conversion. A footer does not record page limits, so those are the
/// converter's (vendor `writer/base.rs`): a spectrum signal facet's pages end at 1,048,576 rows in
/// the point layout and at parquet's 1 MiB page in the chunk layout, a quarter of it on a column that
/// keeps a dictionary (`spectrum_data_writer_props`), a signal facet with an ion-mobility column has
/// twice parquet's dictionary page, and every other facet parquet's limits.
///
/// With parquet's defaults instead — format 1.0, pages of at most 20,000 rows, no sort order — a
/// filter keeping every spectrum grew QC01's point peak facet by 16.2 % and a Thermo point profile
/// facet by 5.6 %; laid out as the source, both are 1.9 % smaller than the source.
///
/// Three differences remain, measured keeping every spectrum (`--rt 0-100000`):
/// * The zstd level, which no footer records (measured on 0.19.x, when the converter wrote at 3 —
///   22 on the chunked timsTOF facet — and this lane at 5; both write at 9 by default since the
///   size policy, `--zstd-level` winning, see [`FilterOpts::zstd_level`]). At the source's own level a chunked spectrum facet comes out at its
///   source's size to 0.08 % (Thermo, Lumos, MFA381, QC01, PXD059079 2485). At level 5, on archives
///   this version converts, a chunk profile facet is 1.1-1.2 % smaller, a chunk centroid facet
///   0.6 % smaller to 0.25 % larger, and the 2485 grid facet 4.2 % larger (1.4-1.5 % with
///   parquet's defaults, whose 1 MiB pages compress better at level 5 than the source's quarter
///   pages).
/// * Page boundaries, which no footer records either: the converter ends a chromatogram facet's
///   page with the chromatogram it is writing (one 25,280-row page on the Thermo run), this lane
///   with the first 1,024-row reader batch past parquet's 20,000 rows, so that facet is 3.7 %
///   (8 KB) larger even at the source's level. A point facet comes out 0.35-0.6 % smaller.
/// * A chunk facet written by 0.16.0 or earlier has dictionary-encoded bounds, which this rewrite
///   re-encodes the converter's way ([`apply_encodings`]): followed, and once the byte cap split
///   the facet into row groups, each group paid its own dictionary (the corpus Lumos peak facet,
///   1 → 4 groups, +1.2 %; MFA381's, 1 → 3, +2.3 % and that archive +1.2 %); re-encoded, the Lumos
///   facet is 0.98 % smaller than its source.
fn apply_layout(
    mut props: parquet::file::properties::WriterPropertiesBuilder,
    source: &ParquetMetaData,
    mode: &CountMode,
) -> parquet::file::properties::WriterPropertiesBuilder {
    use parquet::file::properties::{DEFAULT_DICTIONARY_PAGE_SIZE_LIMIT, DEFAULT_PAGE_SIZE};
    // The converter's format, whatever the source's: an archive written through 0.19.x (format 2.0,
    // DataPage V2) comes out in the writer's format 1.0 like a new conversion (size policy).
    props = props.set_writer_version(mzpeak_prototyping::writer::DATA_PAGE_WRITER_VERSION);
    // Every row group of a converter facet declares the same order. A filter keeps the rows in order
    // and renumbers an index in its own order, so the declaration still holds.
    if let Some(sorted) = source.row_groups().first().and_then(|rg| rg.sorting_columns()) {
        props = props.set_sorting_columns(Some(sorted.clone()));
    }
    let columns = source.file_metadata().schema_descr().columns();
    for (i, column) in columns.iter().enumerate() {
        if source.row_groups().iter().any(|rg| rg.column(i).bloom_filter_offset().is_some()) {
            props = props.set_column_bloom_filter_enabled(column.path().clone(), true);
        }
    }
    let signal = matches!(mode, CountMode::SpectrumData(_) | CountMode::ChromatogramData(_) | CountMode::WavelengthData(_));
    if signal && columns.iter().any(|c| c.path().string().contains("ion_mobility")) {
        props = props.set_dictionary_page_size_limit(DEFAULT_DICTIONARY_PAGE_SIZE_LIMIT * 2);
    }
    match mode {
        // The vendored writer's chunk-facet rule: whole 1 MiB pages, a quarter page on a column that
        // keeps its dictionary ([`apply_encodings`] decided that per column, from the source).
        CountMode::SpectrumData(field) if field == "chunk" => {
            props = props.set_data_page_size_limit(DEFAULT_PAGE_SIZE);
            let decided = props.clone().build();
            for column in columns.iter() {
                if decided.dictionary_enabled(column.path()) {
                    props = props.set_column_data_page_size_limit(column.path().clone(), DEFAULT_PAGE_SIZE / 4);
                }
            }
            props
        }
        // The converter passes parquet's page size, 1,048,576, as the row count.
        CountMode::SpectrumData(_) => props.set_data_page_row_count_limit(DEFAULT_PAGE_SIZE),
        _ => props,
    }
}

/// How the `filter` block's `dropped_index_blocks` names the imaging marker's `mz_range`, a key of a
/// carried block, when the rewrite leaves it out ([`carry_index_metadata`]).
const IMAGING_MZ_RANGE: &str = "imaging.mz_range";

/// Carry the original index `metadata` blocks into `w`, add a `data_processing` entry, and add the
/// `filter` provenance block. `imaging` loses the `images[]` entries of dropped members, and its
/// `mz_range` when spectra were filtered out or it is not the profile's object (0.17.0's array);
/// `encoding_prescan` names its spectrum by the new index ([`renumber_prescan_block`]); `fidelity`
/// is left out when spectra were filtered out, since its point counts and error bounds describe
/// the source archive's facets (the provenance block's `dropped_index_blocks` says so), and is
/// carried unchanged otherwise; `ims_calibration` and every other block are preserved verbatim. The provenance block's `renumbered` lists the entities
/// (`spectrum`, `wavelength_spectrum`) whose kept indices were renumbered 0..n-1, every column holding
/// such an index with them; their ids are the source's.
#[allow(clippy::too_many_arguments)]
fn carry_index_metadata(
    w: &mut ZipArchiveWriter<File>,
    index: &serde_json::Value,
    opts: &FilterOpts,
    input: &Path,
    dropped: &[String],
    injected: &[String],
    spectra: Option<&Survivors>,
    renumbered: &[&str],
    imaging_removed: bool,
    scale_repaired: bool,
    mz: &MzOutcome,
) -> Result<()> {
    // Signal rows left the archive (whole spectra, or points `--mz` cut): a block that counts them
    // no longer describes it.
    let signal_rewritten = spectra.is_some_and(|s| s.kept.len() != s.total) || mz.changed;
    let mut dropped_blocks = if imaging_removed { vec!["imaging"] } else { Vec::new() };
    let empty = serde_json::Map::new();
    let meta = index.get("metadata").and_then(|m| m.as_object()).unwrap_or(&empty);
    let mut step = FilterStep::plan(meta, opts);
    if scale_repaired {
        step.processing["methods"][0]["parameters"].as_array_mut().unwrap().push(serde_json::json!({
            "accession": null, "name": "transformation", "unit": null,
            "value": "materialized historical square-root m/z grid scale 0.0005 verified against both chunk endpoints"
        }));
    }
    let mut meta = meta.clone();
    let filter_method = &step.processing["methods"][0];
    let processing = meta.entry("data_processing_method_list").or_insert_with(|| serde_json::json!([]));
    if let Some(entries) = processing.as_array_mut() {
        for entry in entries.iter_mut() {
            if let Some(methods) = entry.get_mut("methods").and_then(serde_json::Value::as_array_mut) {
                let mut method = filter_method.clone();
                method["order"] = serde_json::json!(methods.iter().filter_map(|m| m["order"].as_i64()).max().unwrap_or(0).saturating_add(1));
                methods.push(method);
            }
        }
        entries.push(step.processing);
    }
    if let Some(software) = step.software {
        if let Some(entries) = meta.entry("software_list").or_insert_with(|| serde_json::json!([])).as_array_mut() {
            entries.push(software);
        }
    }
    if mz.changed {
        // Points were removed from the spectra: a signal transformation, declared like the
        // conversion's own (`fidelity::SIGNAL_TRANSFORMATIONS`).
        if let Some(list) = meta.entry("transformations").or_insert_with(|| serde_json::json!([])).as_array_mut() {
            if !list.iter().any(|t| t == crate::mz_cut::TRANSFORMATION) {
                list.push(crate::mz_cut::TRANSFORMATION.into());
            }
        }
    }
    mzpeak_prototyping::param::normalize_wire_metadata(&mut meta);
    mzpeak_prototyping::param::normalize_legacy_software(&mut meta)
        .map_err(anyhow::Error::msg)?;
    // A rewrite is a new archive: a new UUID, and the input's as the link back to it
    // ([`crate::archive_id`]). An input written before the identifier existed has none to name.
    {
        let source_id = crate::archive_id::of_run(meta.get("run"));
        if source_id.is_none() {
            log::info!(
                "{} carries no archive UUID (mzpeak-convert 0.19.5 and earlier wrote none): the output records no \
                 `{}` link",
                input.display(),
                crate::archive_id::DERIVED_FROM
            );
        }
        let run = meta.entry("run").or_insert_with(|| serde_json::json!({}));
        crate::archive_id::stamp(run, &crate::archive_id::new_urn()?, source_id.as_deref());
    }
    for (k, v) in &meta {
        if k == crate::fidelity::BLOCK && signal_rewritten {
            dropped_blocks.push(crate::fidelity::BLOCK);
        } else if k == "imaging" {
            // An image member `--drop-aux` removed leaves `images[]` with it: it used to stay
            // listed, and a replacement `--image` was listed beside it under the same name.
            let mut block = v.clone();
            // An archive written through 0.19.5 marks itself `is_imaging` alone: the rewrite
            // states the profile's declaration, `enabled`, beside it.
            if crate::imaging::is_marked(&block) && block.get("enabled").is_none() {
                block["enabled"] = true.into();
            }
            if let Some(images) = block.get_mut("images").and_then(|i| i.as_array_mut()) {
                images.retain(|i| !dropped.iter().any(|d| i["archive_path"] == d.as_str()));
            }
            // `mz_range` is the stored m/z range over the source's positioned MS1 spectra, as the
            // object `{"min": …, "max": …}`. It is left out, and listed, where it would not describe
            // this archive: spectra were filtered out (an `--ms-level 2` output kept the MS1 range
            // of spectra it no longer holds), or it is 0.17.0's array `[min, max]`, which was taken
            // over every spectrum of the run and cannot be reshaped into the MS1 range.
            let stale = match block.get("mz_range") {
                Some(_) if mz.changed => Some("--mz removed points from the spectra, and it is the range of the archive read; the rewrite does not recompute it"),
                Some(_) if signal_rewritten => Some("spectra were filtered out, and it is the range of the archive read; the rewrite does not recompute it"),
                Some(r) if !r.is_object() => Some(
                    "it is not the object {min, max} over the MS1 spectra (mzpeak-convert 0.17.0 wrote an array over every spectrum); \
                     converting the run's source writes it",
                ),
                _ => None,
            };
            if let (Some(why), Some(marker)) = (stale, block.as_object_mut()) {
                marker.remove("mz_range");
                log::warn!("metadata.imaging.mz_range is not carried: {why}");
                dropped_blocks.push(IMAGING_MZ_RANGE);
            }
            w.add_index_metadata(k, &block).map_err(|e| anyhow!("index metadata {k}: {e}"))?;
        } else if k == "encoding_prescan" {
            let block = renumber_prescan_block(v, spectra);
            w.add_index_metadata(k, &block).map_err(|e| anyhow!("index metadata {k}: {e}"))?;
        } else {
            w.add_index_metadata(k, v).map_err(|e| anyhow!("index metadata {k}: {e}"))?;
        }
    }
    let mut provenance = serde_json::json!({
        "source": input.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        "rt": opts.rt.map(|(a, b)| serde_json::json!([a, b])),
        "ms_level": opts.ms_levels,
        "dropped_aux": dropped,
        "injected_aux": injected,
        "renumbered": renumbered,
        "tool_version": env!("CARGO_PKG_VERSION"),
    });
    // The keys of the newer options appear only when they are given, so a rewrite without them
    // writes the block it always wrote.
    if !opts.keep_aux.is_empty() {
        provenance["kept_aux"] = opts.keep_aux.clone().into();
    }
    if !opts.add_files.is_empty() {
        provenance["added_files"] = opts.add_files.iter().map(|a| a.name.clone()).collect::<Vec<_>>().into();
    }
    if let Some(ranges) = &opts.mz {
        let mut block = ranges.to_json();
        let count = |cut: Option<&crate::mz_cut::FacetPlan>| cut.map(|c| {
            let mut v = serde_json::json!({
                "spectra_changed": c.spectra_changed(),
                "points_removed": c.points_removed(),
            });
            // Only when it happened: a numpress chunk compressed under another fixed point.
            if c.numpress_reencoded > 0 {
                v["numpress_chunks_reencoded"] = c.numpress_reencoded.into();
                v["numpress_max_abs_mz_change"] = c.numpress_max_error.into();
            }
            v
        });
        block["spectra_data"] = count(mz.data).unwrap_or(serde_json::Value::Null);
        block["spectra_peaks"] = count(mz.peaks).unwrap_or(serde_json::Value::Null);
        block["recomputed"] = serde_json::json!([
            "number_of_data_points", "number_of_peaks", "total_ion_current", "base_peak_mz",
            "base_peak_intensity", "lowest_observed_mz", "highest_observed_mz", "auxiliary_arrays"
        ]);
        block["unchanged"] = if mz.summed.ids.is_empty() {
            "precursors, selected ions and isolation windows; the scan windows; wavelength \
            spectra; the chromatograms, so a TIC or base-peak chromatogram summed over the spectra no longer \
            matches the m/z-filtered spectra; an embedded mzQC, which describes the spectra before the filter".into()
        } else {
            // The converter's own sums follow the cut; what else the archive holds does not.
            block["summed_chromatograms_recomputed"] = mz.summed.ids.clone().into();
            "precursors, selected ions and isolation windows; the scan windows; wavelength \
            spectra; the chromatograms other than the TIC and base-peak chromatograms this converter summed over \
            the spectra (`summed_chromatograms_recomputed`), so another TIC or base-peak chromatogram no longer \
            matches the m/z-filtered spectra; an embedded mzQC, which describes the spectra before the filter".into()
        };
        provenance["mz"] = block;
    }
    if !dropped_blocks.is_empty() {
        provenance["dropped_index_blocks"] = dropped_blocks.into();
    }
    w.add_index_metadata("filter", &provenance)
        .map_err(|e| anyhow!("index metadata filter: {e}"))?;
    Ok(())
}

/// `--pixel-size` on the rewrite lane: the archive's grid entry (`metadata.scan_settings_list`, the
/// one stating `IMS:1000042/43`) gains the size by the lanes' one rule
/// ([`crate::imaging::apply_user_pixel_size`]: written where the archive states none, refused where
/// it states a different one unless `--force`), and the `metadata.imaging` marker
/// (`pixel_size_um`, `pixel_size_source`, `provenance.pixel_size`), the `transformations` list and
/// the `imaging_pixel_size` rows are brought along, in the index the rewrite carries. An archive
/// that is not imaging has no grid to size and is refused.
fn apply_user_pixel_size(index: &mut serde_json::Value, user: &crate::imaging::UserPixelSize, input: &Path) -> Result<()> {
    use crate::imaging::{SOURCE_USER_SUPPLIED, USER_SUPPLIED, USER_SUPPLIED_PROVENANCE};
    let Some(meta) = index.get_mut("metadata").and_then(|m| m.as_object_mut()) else {
        bail!("--pixel-size: {} has no index metadata", input.display());
    };
    if !meta.get("imaging").is_some_and(crate::imaging::is_marked) {
        bail!(
            "--pixel-size: {} is not an imaging archive (no metadata.imaging marker): there is no pixel grid to size",
            input.display()
        );
    }
    let list: Vec<mzpeak_prototyping::param::ScanSettings> = match meta.get("scan_settings_list") {
        Some(v) => serde_json::from_value(v.clone()).context("reading the archive's scan_settings_list")?,
        None => Vec::new(),
    };
    let mut list: Vec<mzdata::meta::ScanSettings> = list.into_iter().map(Into::into).collect();
    let Some(grid) = crate::imaging::grid_mut(&mut list) else {
        bail!("--pixel-size: {} states no pixel grid (IMS:1000042/43) in its scan settings: there is no grid to size", input.display());
    };
    let Some(row) = crate::imaging::apply_user_pixel_size(grid, user, "the archive's scan settings")? else {
        return Ok(());
    };
    let size = crate::imaging::pixel_size_um(grid);
    let back: Vec<mzpeak_prototyping::param::ScanSettings> = list.iter().map(Into::into).collect();
    meta.insert("scan_settings_list".into(), serde_json::to_value(back).context("writing the scan_settings_list")?);
    if let Some(arr) = meta.entry("transformations").or_insert_with(|| serde_json::json!([])).as_array_mut() {
        if !arr.iter().any(|e| e == USER_SUPPLIED) {
            arr.push(USER_SUPPLIED.into());
        }
    }
    if let Some(marker) = meta.get_mut("imaging") {
        if let Some((x, y)) = size {
            marker["pixel_size_um"] = serde_json::json!({"x": x, "y": y});
        }
        marker["pixel_size_source"] = SOURCE_USER_SUPPLIED.into();
        marker["provenance"]["pixel_size"] = USER_SUPPLIED_PROVENANCE.into();
    }
    if let Some(arr) = meta.entry("imaging_pixel_size").or_insert_with(|| serde_json::json!([])).as_array_mut() {
        arr.push(row);
    }
    Ok(())
}

/// The `encoding_prescan` block of a rewrite. Its `int32_fallback.spectrum_index` is the spectrum whose
/// intensity made the converter give up int32 intensities, by index: it takes that spectrum's new
/// index, and null when the spectrum was filtered out. Carried verbatim, it named whichever spectrum
/// took the old number. `spectra` `None` (nothing renumbered) leaves the block as it is.
fn renumber_prescan_block(block: &serde_json::Value, spectra: Option<&Survivors>) -> serde_json::Value {
    let mut block = block.clone();
    let old = block.pointer("/int32_fallback/spectrum_index").and_then(serde_json::Value::as_u64);
    if let (Some(s), Some(old)) = (spectra, old) {
        block["int32_fallback"]["spectrum_index"] = s.kept.get(old).map_or(serde_json::Value::Null, Into::into);
    }
    block
}

/// The id of the `data_processing_method_list` entry a rewrite records itself under; a second
/// rewrite's is `mzpeak_convert_filter_2`.
pub(crate) const PROCESSING_ID: &str = "mzpeak_convert_filter";

/// How a rewrite records itself in the index: a `data_processing_method_list` entry under a free
/// id, whose method names the software entry of the VERSION THAT RAN — the source's own, when this
/// version wrote the source, else a new one under a free id (`mzpeak-convert_2` beside the
/// `mzpeak-convert` of the version that converted). The ids follow the converter's rule
/// (`crate::own_software`, `crate::free_id`). Through 0.17.0-rc.1 the entry's id was fixed and its
/// method named `mzpeak-convert` whatever that entry's version: filtering a 0.16.0 archive credited
/// the step to 0.16.0, and filtering the result again wrote `mzpeak_convert_filter` twice.
///
/// The step is recorded in the INDEX, like the `filter` block. The Parquet footers of the metadata
/// facets (`spectra_metadata*.parquet`, `chromatograms_data.parquet`) keep the two lists as the
/// conversion wrote them, in a rewritten facet and in one copied verbatim alike: a `--drop-aux` or
/// `--ms-level` rewrite copies some of those members byte for byte, so footers updated where a
/// facet happens to be rewritten would disagree with each other; the index is the one place that
/// states the archive's history.
struct FilterStep {
    /// The entry to append to `data_processing_method_list`.
    processing: serde_json::Value,
    /// The entry to append to `software_list`, unless the source holds this version's.
    software: Option<serde_json::Value>,
}

impl FilterStep {
    fn plan(meta: &serde_json::Map<String, serde_json::Value>, opts: &FilterOpts) -> Self {
        let version = env!("CARGO_PKG_VERSION");
        let entries = |key: &str| meta.get(key).and_then(|l| l.as_array()).map(Vec::as_slice).unwrap_or_default();
        let id_of = |e: &serde_json::Value| e["id"].as_str().map(str::to_string);
        let mut taken: HashSet<String> =
            entries("software_list").iter().chain(entries("data_processing_method_list")).filter_map(id_of).collect();
        let own = entries("software_list")
            .iter()
            .find(|e| e["version"] == version && e["id"].as_str().is_some_and(|id| crate::is_numbered_id(id, crate::OWN_SOFTWARE_ID)))
            .and_then(id_of);
        let (software_id, software) = match own {
            Some(id) => (id, None),
            None => {
                let id = crate::free_id(crate::OWN_SOFTWARE_ID, &mut taken);
                let entry = serde_json::json!({
                    "id": id,
                    "version": version,
                    "parameters": [{"accession": "MS:1000799", "name": "custom unreleased software tool", "unit": null, "value": crate::OWN_SOFTWARE_ID}]
                });
                (id, Some(entry))
            }
        };
        let id = crate::free_id(PROCESSING_ID, &mut taken);
        Self { processing: filter_processing_entry(opts, &id, &software_id), software }
    }
}

/// An mzML-style data_processing method entry describing this filter operation.
fn filter_processing_entry(opts: &FilterOpts, id: &str, software: &str) -> serde_json::Value {
    let mut desc = String::from("mzpeak-convert filter");
    if let Some((a, b)) = opts.rt {
        desc.push_str(&format!(" rt={a}-{b}"));
    }
    if !opts.ms_levels.is_empty() {
        desc.push_str(&format!(" ms_level={:?}", opts.ms_levels));
    }
    if !opts.drop_aux.is_empty() {
        desc.push_str(&format!(" drop_aux={:?}", opts.drop_aux));
    }
    if !opts.keep_aux.is_empty() {
        desc.push_str(&format!(" keep_aux={:?}", opts.keep_aux));
    }
    if !opts.add_files.is_empty() {
        desc.push_str(&format!(" add_file={:?}", opts.add_files.iter().map(|a| a.name.as_str()).collect::<Vec<_>>()));
    }
    if let Some(ranges) = &opts.mz {
        desc.push_str(&format!(" mz=[{}]", ranges.describe()));
    }
    serde_json::json!({
        "id": id,
        "methods": [{
            "order": 1,
            "software_id": software,
            "parameters": [
                {"accession": null, "name": "filter options", "unit": null, "value": desc},
                {"accession": "MS:1001486", "name": "data filtering", "unit": null, "value": null}
            ]
        }]
    })
}

/// Map member name → FileEntry from the original index `files` list.
fn index_file_entries(index: &serde_json::Value) -> Result<HashMap<String, FileEntry>> {
    let files: Vec<FileEntry> = serde_json::from_value(index["files"].clone()).context("parsing the manifest's files list")?;
    Ok(files.into_iter().map(|entry| (entry.name.clone(), entry)).collect())
}

/// `--extract-mzqc`: write the mzQC embedded in the archive `input` to `dest`, after checking its
/// bytes against the SHA-512 the index records. The same path as `--extract` ([`write_member`]): an
/// exclusive temporary beside `dest`, renamed onto it once the hash matches; an existing `dest` needs
/// `force`.
pub fn extract_mzqc(input: &Path, dest: &Path, force: bool) -> Result<()> {
    let (mut archive, index) = RewriteInput::open(input)?;
    archive.refuse_duplicate_names(input)?;
    let entry = crate::mzqc::find_entry(&index)
        .with_context(|| format!("{} holds no mzQC (no index entry with {} or named {})", input.display(), crate::mzqc::FORMAT_ACCESSION, crate::mzqc::MEMBER))?;
    let name = entry["name"].as_str().context("the mzQC index entry has no name")?.to_string();
    let recorded = indexed_checksum(&index, &name, input)?
        .with_context(|| format!("{name} in {} is not listed in its index", input.display()))?;
    if std::fs::symlink_metadata(dest).is_ok() && !force {
        bail!("{} exists (use --force to overwrite)", dest.display());
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let size = write_member(&mut archive, &name, Some(&recorded), dest, force, &|| Ok(()))
        .with_context(|| format!("{name} in {}", input.display()))?;
    println!("extracted:     {name} -> {} ({size} bytes, SHA-512 checked)", dest.display());
    Ok(())
}

/// The SHA-512 the index records for member `name`: `None` when the index does not list it; an
/// error when it lists it twice, or without a checksum (Draft 6 requires one for every member).
fn indexed_checksum(index: &serde_json::Value, name: &str, input: &Path) -> Result<Option<String>> {
    let entries: Vec<&serde_json::Value> = index["files"].as_array().into_iter().flatten().filter(|e| e["name"] == name).collect();
    match entries.as_slice() {
        [] => Ok(None),
        [entry] => match entry["checksum"].as_str() {
            Some(sum) => Ok(Some(sum.to_string())),
            None => bail!(
                "{name} in {}: its index entry records no SHA-512 checksum (Draft 6 requires one for every member); \
                 not extracted",
                input.display()
            ),
        },
        _ => bail!("{name} in {} is listed {} times in its index; not extracted", input.display(), entries.len()),
    }
}

/// `--extract GLOB… [--extract-dir DIR]`: write every member of `input` a glob matches below `dir`,
/// under its member name, each checked against the SHA-512 its index entry records.
///
/// Everything is checked before anything is created: every glob matches a member; no member name is
/// unsafe ([`check_member_name`]: absolute, `..`, a backslash, a `:`, a Windows device name); the
/// archive holds no member name twice, in its ZIP directory or in its index, and every selected
/// member its index lists has a checksum; no two targets collide where a case-insensitive or
/// Unicode-normalising filesystem would make them one file ([`collision_key`]), and none is a
/// directory another target needs; every path component that exists below `dir` is a real
/// directory, not a symbolic link; and no target exists, unless `force`. Then each member is
/// streamed into an exclusively created temporary file (a random name, `O_EXCL`) in its target's
/// directory while its SHA-512 is taken, and renamed onto the target only when the hash matches, after
/// the directories are checked again. A concurrent local process that swaps a checked directory for
/// a link between that last check and the rename is not defended against (the manual says so).
pub fn extract_members(input: &Path, globs: &[String], dir: &Path, force: bool) -> Result<()> {
    let (mut archive, index) = RewriteInput::open(input)?;
    archive.refuse_duplicate_names(input)?;
    let files = index_file_entries(&index)?;
    let names = archive.names(&files);
    let unmatched: Vec<&String> = globs.iter().filter(|g| !names.iter().any(|n| glob_match(g, n))).collect();
    if !unmatched.is_empty() {
        bail!(
            "--extract: {unmatched:?} match no member of {}; nothing was extracted (`mzpeak-convert {}` lists them)",
            input.display(),
            input.display()
        );
    }
    let matched: Vec<&String> = names.iter().filter(|n| globs.iter().any(|g| glob_match(g, n))).collect();
    let root = match dir.canonicalize() {
        Ok(root) => root,
        Err(_) if !dir.exists() => std::path::absolute(dir).with_context(|| format!("resolving {}", dir.display()))?,
        Err(e) => return Err(e).with_context(|| format!("resolving {}", dir.display())),
    };
    let mut plans: Vec<(String, Vec<String>, Option<String>)> = Vec::with_capacity(matched.len());
    let mut keys: HashMap<String, &String> = HashMap::new();
    let mut dirs: HashMap<String, &String> = HashMap::new();
    for name in &matched {
        check_member_name(name).with_context(|| format!("--extract: member {name:?} of {} would not be written below {}", input.display(), dir.display()))?;
        let recorded = indexed_checksum(&index, name, input)?;
        let parts: Vec<String> = name.split('/').map(str::to_string).collect();
        let key = collision_key(name);
        if let Some(other) = keys.insert(key.clone(), name) {
            bail!("--extract: {other:?} and {name:?} would be one file on a case-insensitive or Unicode-normalising filesystem; nothing was extracted");
        }
        for k in 1..parts.len() {
            dirs.insert(collision_key(&parts[..k].join("/")), name);
        }
        plans.push(((*name).clone(), parts, recorded));
    }
    for (key, name) in &keys {
        if let Some(other) = dirs.get(key) {
            bail!("--extract: {name:?} is a file where {other:?} needs a directory; nothing was extracted");
        }
    }
    for (name, parts, _) in &plans {
        check_below(&root, parts, force).with_context(|| format!("--extract {name}"))?;
    }
    // Everything checked: now the directories and files.
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", dir.display()))?;
    let root = root.canonicalize().with_context(|| format!("resolving {}", dir.display()))?;
    for (name, parts, recorded) in &plans {
        let mut parent = root.clone();
        for part in &parts[..parts.len() - 1] {
            parent.push(part);
            match std::fs::symlink_metadata(&parent) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!("{}: {} is no longer a directory; stopped", name, parent.display()),
                Err(_) => match std::fs::create_dir(&parent) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::symlink_metadata(&parent).is_ok_and(|m| m.is_dir()) => {}
                    Err(e) => return Err(e).with_context(|| format!("creating {}", parent.display())),
                },
            }
        }
        let target = parent.join(&parts[parts.len() - 1]);
        let recheck = || check_below(&root, parts, force).map(|_| ());
        let size = write_member(&mut archive, name, recorded.as_deref(), &target, force, &recheck)
            .with_context(|| format!("{name} in {}", input.display()))?;
        if recorded.is_none() {
            log::warn!("{name} is not listed in the archive index (no SHA-512 to check against); extracted unchecked");
        }
        println!("extracted:     {name} -> {} ({size} bytes{})", target.display(), if recorded.is_some() { ", SHA-512 checked" } else { ", unchecked" });
    }
    Ok(())
}

/// The target of member path `parts` below `root`, after checking that every component that exists
/// on the way is a real directory (not a symbolic link, not a file) and that the target is not a
/// directory, nor an existing file without `force`.
fn check_below(root: &Path, parts: &[String], force: bool) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => bail!("{} is a symbolic link; nothing is extracted through one", path.display()),
            Ok(m) if !m.is_dir() => bail!("{} is not a directory", path.display()),
            Ok(_) => {}
            Err(_) => {
                // Nothing below a component that does not exist yet exists either.
                path.extend(&parts[parts.len() - 1..]);
                return Ok(path);
            }
        }
    }
    path.push(&parts[parts.len() - 1]);
    if let Ok(m) = std::fs::symlink_metadata(&path) {
        if m.is_dir() {
            bail!("{} is a directory", path.display());
        }
        if !force {
            bail!("{} exists (use --force to overwrite); nothing was extracted", path.display());
        }
    }
    Ok(path)
}

/// Where a case-insensitive, Unicode-normalising filesystem (APFS, HFS+, NTFS) could make two
/// names one: lower-cased, combining marks dropped, and a Latin letter with a diacritic (precomposed,
/// or a base letter a combining mark followed) folded to one placeholder. Conservative: two names
/// that differ only in accents are taken to collide.
fn collision_key(name: &str) -> String {
    let combining = |c: char| matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F);
    let chars: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    let mut key = String::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        if combining(c) {
            continue;
        }
        let accented = chars.get(i + 1).is_some_and(|&n| combining(n)) && c.is_alphabetic();
        if accented || matches!(c as u32, 0x00C0..=0x024F) && c.is_alphabetic() {
            key.push('\u{FFFD}');
        } else {
            key.push(c);
        }
    }
    key
}

/// Stream member `name` into an exclusively created temporary file in `dest`'s directory, hashing
/// it on the way, and rename it onto `dest` once the SHA-512 matches `recorded` (any, when there is
/// none) and `recheck` passes. A mismatch removes the temporary and leaves `dest` as it was.
fn write_member(archive: &mut RewriteInput, name: &str, recorded: Option<&str>, dest: &Path, force: bool, recheck: &dyn Fn() -> Result<()>) -> Result<u64> {
    use sha2::Digest;
    use std::io::Write;
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let base = dest.file_name().and_then(|n| n.to_str()).unwrap_or("member");
    // A random name, created with O_EXCL: nothing planted at a predictable name is followed or reused.
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{base}."))
        .suffix(".mzpc-part")
        .tempfile_in(parent)
        .with_context(|| format!("creating a temporary file in {}", parent.display()))?;
    let mut hasher = sha2::Sha512::new();
    let mut size = 0u64;
    {
        let mut src = archive.open_member(name)?;
        let mut out = std::io::BufWriter::new(tmp.as_file_mut());
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).with_context(|| format!("writing {}", dest.display()))?;
            size += n as u64;
        }
        out.flush().with_context(|| format!("writing {}", dest.display()))?;
    }
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if let Some(recorded) = recorded {
        if !recorded.eq_ignore_ascii_case(&digest) {
            bail!("the member does not match the SHA-512 its index entry records; not extracted");
        }
    }
    recheck()?;
    if force {
        tmp.persist(dest).map_err(|e| e.error).with_context(|| format!("writing {}", dest.display()))?;
    } else {
        tmp.persist_noclobber(dest).map_err(|e| e.error).with_context(|| format!("writing {} (it appeared meanwhile; use --force to overwrite)", dest.display()))?;
    }
    Ok(size)
}

enum RewriteInput {
    Zip(zip::ZipArchive<BufReader<File>>),
    Directory(PathBuf),
}

impl RewriteInput {
    fn open(path: &Path) -> Result<(Self, serde_json::Value)> {
        let mut input = if path.is_dir() {
            Self::Directory(path.to_path_buf())
        } else {
            Self::Zip(zip::ZipArchive::new(BufReader::new(File::open(path)?))?)
        };
        let index = serde_json::from_slice(&input.read("mzpeak_index.json")?)
            .context("parsing mzpeak_index.json")?;
        Ok((input, index))
    }

    fn open_member(&mut self, name: &str) -> Result<Box<dyn Read + '_>> {
        match self {
            Self::Zip(zip) => Ok(Box::new(zip.by_name(name).with_context(|| format!("opening member {name}"))?)),
            Self::Directory(path) => {
                let member = mzpeak_prototyping::archive::directory_member_path(path, name)?;
                Ok(Box::new(BufReader::new(File::open(member)?)))
            }
        }
    }

    fn read(&mut self, name: &str) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open_member(name)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn inspect_parquet(&mut self, archive_path: &Path, entry: &FileEntry, allow_legacy_scale: bool, default_processing: Option<&str>) -> Result<FooterRepair> {
        use mzpeak_prototyping::archive::ArchiveFacetReader;

        let name = &entry.name;
        let member = match self {
            Self::Zip(zip) => {
                let zip_member = zip.by_name(name)?;
                if zip_member.compression() != zip::CompressionMethod::Stored {
                    drop(zip_member);
                    let bytes = bytes::Bytes::from(self.read(name)?);
                    let mut repair = FooterRepair::inspect_reader(ParquetRecordBatchReaderBuilder::try_new(bytes.clone())?, entry, allow_legacy_scale, default_processing)?;
                    repair.source_cv_usage = parquet_cv_usage(bytes, entry)?;
                    return Ok(repair);
                }
                ArchiveFacetReader::new(File::open(archive_path)?, zip_member.data_start(), zip_member.size(), 0)
            }
            Self::Directory(path) => {
                let file = File::open(mzpeak_prototyping::archive::directory_member_path(path, name)?)?;
                let size = file.metadata()?.len();
                ArchiveFacetReader::new(file, 0, size, 0)
            }
        };
        let builder = ParquetRecordBatchReaderBuilder::try_new(member.try_clone()?)?;
        let mut repair = FooterRepair::inspect_reader(builder, entry, allow_legacy_scale, default_processing)?;
        repair.source_cv_usage = parquet_cv_usage(member, entry)?;
        Ok(repair)
    }

    /// Refuse a ZIP whose central directory holds a member name twice: the `zip` crate keeps one of
    /// them, so which bytes a name stands for would be the reader's choice.
    fn refuse_duplicate_names(&self, input: &Path) -> Result<()> {
        let Self::Zip(zip) = self else { return Ok(()) };
        let stated = central_directory_entries(input)?;
        if stated != zip.len() as u64 {
            bail!(
                "{}: its ZIP directory lists {stated} entries for {} distinct names, so a member name occurs twice; \
                 nothing was extracted",
                input.display(),
                zip.len()
            );
        }
        Ok(())
    }

    fn names(&self, files: &HashMap<String, FileEntry>) -> Vec<String> {
        match self {
            Self::Zip(zip) => zip.file_names().filter(|name| !name.ends_with('/')).map(str::to_owned).collect(),
            Self::Directory(_) => {
                let mut names = files.keys().cloned().collect::<Vec<_>>();
                names.sort_unstable();
                names.push("mzpeak_index.json".to_owned());
                names
            }
        }
    }
}

fn has_positioned_scan(bytes: &[u8], kept: Option<&Renumber>) -> Result<bool> {
    let facet = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    let columns = ["source_index", "position_x", "position_y"];
    let roots = columns.map(|name| facet.schema().index_of(name));
    let [Ok(source), Ok(x), Ok(y)] = roots else { return Ok(false) };
    let projection = ProjectionMask::roots(facet.parquet_schema(), [source, x, y]);
    for batch in facet.with_projection(projection).build()? {
        let batch = batch?;
        let Some(source) = batch.column_by_name("source_index").and_then(to_u64) else { return Ok(false) };
        let (x, y) = (batch.column_by_name("position_x").unwrap(), batch.column_by_name("position_y").unwrap());
        if (0..batch.num_rows()).any(|row| x.is_valid(row) && y.is_valid(row)
            && kept.is_none_or(|k| source.is_valid(row) && k.contains(source.value(row))))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The entry count a ZIP's end-of-central-directory record states (its ZIP64 record's when present).
fn central_directory_entries(path: &Path) -> Result<u64> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let tail_len = len.min(65_557);
    f.seek(SeekFrom::Start(len - tail_len))?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail)?;
    let eocd = (0..tail.len().saturating_sub(21)).rev()
        .find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| anyhow!("{}: no ZIP end-of-central-directory record", path.display()))?;
    let total = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]) as u64;
    if total != 0xFFFF || eocd < 20 || tail[eocd - 20..eocd - 16] != [0x50, 0x4b, 0x06, 0x07] {
        return Ok(total);
    }
    let at = u64::from_le_bytes(tail[eocd - 12..eocd - 4].try_into().unwrap());
    f.seek(SeekFrom::Start(at))?;
    let mut record = [0u8; 40];
    f.read_exact(&mut record)?;
    if record[..4] != [0x50, 0x4b, 0x06, 0x06] {
        bail!("{}: a broken ZIP64 end-of-central-directory record", path.display());
    }
    Ok(u64::from_le_bytes(record[32..40].try_into().unwrap()))
}

/// Synthesize a FileEntry for a member absent from the original index files list.
fn synthesize_entry(name: &str) -> FileEntry {
    FileEntry::new(name.to_string(), EntityType::Other("other".into()), DataKind::Other("other".into()))
}

// ── glob ────────────────────────────────────────────────────────────────────────────────────────

/// Minimal wildcard match: `*` matches any run (including `/`), `?` matches one char. Anchored.
fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn m(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => m(&p[1..], t) || (!t.is_empty() && m(p, &t[1..])),
            Some('?') => !t.is_empty() && m(&p[1..], &t[1..]),
            Some(&c) => !t.is_empty() && t[0] == c && m(&p[1..], &t[1..]),
        }
    }
    m(&p, &t)
}

// ── parquet / arrow small helpers ────────────────────────────────────────────────────────────────

fn bytes_of(b: &[u8]) -> bytes::Bytes {
    bytes::Bytes::copy_from_slice(b)
}

fn parquet_schema(bytes: &[u8]) -> Result<SchemaRef> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    Ok(builder.schema().clone())
}

fn parquet_row_count(bytes: &[u8]) -> Result<i64> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes))?;
    Ok(builder.metadata().file_metadata().num_rows())
}

/// A facet view that works across BOTH metadata layouts.
///
/// Up to v0.6.0 a metadata facet was a nested struct column inside one packed table
/// (`spectrum`, `scan`, `precursor`, `selected_ion`). From v0.7.0 each facet is its own Parquet
/// file whose columns sit at the top level. Existing archives stay readable until they are
/// reconverted, so every read path resolves through here: nested struct if present, otherwise the
/// batch itself viewed as a struct. Arrow arrays are Arc-backed, so the clone is a refcount bump.
fn facet_view(batch: &RecordBatch, name: &str) -> Option<StructArray> {
    if let Some(s) = struct_col(batch, name) {
        return Some(s.clone());
    }
    // Split layout: the facet IS the file. Only treat it as such when the expected key column is
    // present, so a genuinely absent facet still reports absent rather than yielding a bogus view.
    let key = if name == "spectrum" || name == "chromatogram" { "index" } else { "source_index" };
    if batch.column_by_name(key).is_some() {
        return Some(StructArray::from(batch.clone()));
    }
    None
}

/// Read a CV-mapped column under either naming scheme: the v0.7.0 bare name (`ms_level`) or the
/// pre-0.7.0 inflected name (`MS_1000511_ms_level`).
fn cv_child<'a>(s: &'a StructArray, bare: &str, inflected: &str) -> Option<&'a arrow::array::ArrayRef> {
    s.column_by_name(bare).or_else(|| s.column_by_name(inflected))
}

fn struct_col<'a>(batch: &'a RecordBatch, name: &str) -> Option<&'a StructArray> {
    batch.column_by_name(name)?.as_any().downcast_ref::<StructArray>()
}

fn u64_child<'a>(s: &'a StructArray, name: &str) -> Option<&'a UInt64Array> {
    s.column_by_name(name)?.as_any().downcast_ref::<UInt64Array>()
}

/// A float child of `s` as f64, whatever width it is stored in: the time axis of a chromatogram the
/// mzML lane carried from a PDA or DAD run is float32, and was taken for no time axis at all. Only
/// read to decide which rows a window keeps; the column itself is written back in its own type.
fn float_child(s: &StructArray, name: &str) -> Option<Float64Array> {
    let values = lossless(s.column_by_name(name), DataType::is_floating, &DataType::Float64)?;
    values.as_any().downcast_ref::<Float64Array>().cloned()
}

/// A string child of `s` as a `LargeStringArray`, whatever offset width it is stored in (Draft 6:
/// `string` and `large_string` are equivalent; a third-party `string` id column was ignored, so a
/// spectrum filter dropped no dangling precursor link and reported none). `None` when the child is
/// absent; an error when it is present but not a string.
fn lstr_child(s: &StructArray, name: &str) -> Result<Option<arrow::array::LargeStringArray>> {
    let Some(col) = s.column_by_name(name) else { return Ok(None) };
    match col.data_type() {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            use arrow::array::AsArray;
            Ok(Some(arrow::compute::cast(col, &DataType::LargeUtf8)?.as_string::<i64>().clone()))
        }
        other => bail!("{name} is {other}, not a string column"),
    }
}

/// `col` cast to `to` when its type passes `kind` and every value converts exactly; `None` when the
/// column is absent, of another kind, or holds a value that does not fit.
fn lossless(col: Option<&ArrayRef>, kind: fn(&DataType) -> bool, to: &DataType) -> Option<ArrayRef> {
    let col = col.filter(|c| kind(c.data_type()))?;
    let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
    arrow::compute::cast_with_options(col, to, &opts).ok()
}

/// Coerce any integer array to a UInt64Array (owned) for uniform key handling.
fn to_u64(a: &ArrayRef) -> Option<UInt64Array> {
    use arrow::compute::cast;
    let out = cast(a, &DataType::UInt64).ok()?;
    out.as_any().downcast_ref::<UInt64Array>().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row's point count is its first non-null intensity list, whichever column holds it.
    #[test]
    fn points_are_counted_per_row_across_intensity_columns() {
        let list = |rows: Vec<Option<Vec<f32>>>| -> ArrayRef {
            let mut b = LargeListBuilder::new(arrow::array::Float32Builder::new());
            for r in rows {
                match r {
                    Some(v) => {
                        b.values().append_slice(&v);
                        b.append(true);
                    }
                    None => b.append(false),
                }
            }
            Arc::new(b.finish())
        };
        let a = list(vec![Some(vec![1.0, 2.0]), None, Some(vec![])]);
        let b = list(vec![None, Some(vec![1.0, 2.0, 3.0]), None]);
        let fields: arrow::datatypes::Fields = vec![Field::new("intensity", a.data_type().clone(), true), Field::new("alt", b.data_type().clone(), true)].into();
        let s = StructArray::new(fields, vec![a, b], None);
        assert_eq!(spectrum_points(&s, "intensity", &[]), Some(2));
        assert_eq!(spectrum_points(&s, "intensity", &["alt".to_string()]), Some(5));
    }

    /// In-memory Parquet holding `columns`, nullable as the writer declares them, with `kv` in its footer.
    fn parquet(columns: Vec<(&str, ArrayRef)>, kv: &[(&str, &str)]) -> Vec<u8> {
        let batch = RecordBatch::try_from_iter_with_nullable(columns.into_iter().map(|(name, c)| (name, c, true))).unwrap();
        let kv = kv.iter().map(|(k, v)| KeyValue::new(k.to_string(), v.to_string())).collect();
        let props = WriterProperties::builder().set_key_value_metadata(Some(kv)).build();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, batch.schema(), Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        buf
    }

    fn footer_keys(bytes: &[u8]) -> Vec<String> {
        let b = ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes)).unwrap();
        b.metadata().file_metadata().key_value_metadata().map_or(vec![], |kvs| kvs.iter().map(|kv| kv.key.clone()).collect())
    }

    /// #20 review: another integer width for `ms_level` and float width for `time` are cast, not
    /// refused; an `ms_level` that does not fit UInt8, or a float one, is refused.
    #[test]
    fn survivors_cast_retyped_predicate_columns() {
        let meta = |ms: ArrayRef, time: ArrayRef| {
            parquet(vec![("index", Arc::new(UInt64Array::from(vec![0u64, 1])) as ArrayRef), ("ms_level", ms), ("time", time)], &[])
        };
        let opts = FilterOpts { ms_levels: vec![2], rt: Some((0.0, 1.0)), ..Default::default() };
        let survivors = |bytes: &[u8]| compute_survivors(ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes)).unwrap(), &opts);
        let retyped = meta(Arc::new(arrow::array::Int32Array::from(vec![1, 2])), Arc::new(arrow::array::Float32Array::from(vec![0.5f32, 0.5])));
        let s = survivors(&retyped).unwrap();
        assert_eq!((s.kept.kept, s.total), (vec![1], 2));
        let too_wide = meta(Arc::new(arrow::array::Int32Array::from(vec![1, 300])), Arc::new(Float64Array::from(vec![0.5, 0.5])));
        assert!(survivors(&too_wide).is_err(), "an ms_level of 300 does not fit UInt8");
        let float_level = meta(Arc::new(Float64Array::from(vec![1.0, 2.0])), Arc::new(Float64Array::from(vec![0.5, 0.5])));
        assert!(survivors(&float_level).is_err(), "a float ms_level is not cast");
    }

    /// The step a rewrite records: under a free processing id, naming software of the version that
    /// ran. An archive another version converted (its `mzpeak-convert` is 0.16.0) gets this version's
    /// entry beside it and the step names that one — through 0.17.0-rc.1 the step named
    /// `mzpeak-convert`, crediting the filter to 0.16.0; an archive this version wrote, or already
    /// filtered, reuses the entry it holds and numbers the step.
    #[test]
    fn a_rewrite_names_the_version_that_ran_under_free_ids() {
        let version = env!("CARGO_PKG_VERSION");
        let opts = FilterOpts { rt: Some((1.0, 2.0)), ..Default::default() };
        let index = |software: serde_json::Value, processing: serde_json::Value| {
            serde_json::json!({"software_list": software, "data_processing_method_list": processing})
        };
        let plan = |index: &serde_json::Value| FilterStep::plan(index.as_object().unwrap(), &opts);
        let step = |s: &FilterStep| (s.processing["id"].as_str().unwrap().to_string(), s.processing["methods"][0]["software_id"].as_str().unwrap().to_string());

        let older = index(
            serde_json::json!([{"id": "Xcalibur", "version": ""}, {"id": "mzpeak-convert", "version": "0.16.0"}]),
            serde_json::json!([{"id": "mzpeak_convert_conversion"}]),
        );
        let s = plan(&older);
        assert_eq!(step(&s), ("mzpeak_convert_filter".to_string(), "mzpeak-convert_2".to_string()));
        let added = s.software.expect("this version's software entry");
        assert_eq!((added["id"].as_str(), added["version"].as_str()), (Some("mzpeak-convert_2"), Some(version)));
        assert_eq!(added["parameters"][0]["accession"], "MS:1000799");
        assert_eq!(s.processing["methods"][0]["parameters"][0]["value"], "mzpeak-convert filter rt=1-2");

        // That result, filtered again by this version: its own entry, the next step id.
        let again = index(
            serde_json::json!([{"id": "mzpeak-convert", "version": "0.16.0"}, {"id": "mzpeak-convert_2", "version": version}]),
            serde_json::json!([{"id": "mzpeak_convert_conversion"}, {"id": "mzpeak_convert_filter"}]),
        );
        let s = plan(&again);
        assert_eq!(step(&s), ("mzpeak_convert_filter_2".to_string(), "mzpeak-convert_2".to_string()));
        assert!(s.software.is_none(), "the entry is there");

        // An archive of this version; and an index without either list.
        let own = index(serde_json::json!([{"id": "mzpeak-convert", "version": version}]), serde_json::json!([]));
        let s = plan(&own);
        assert_eq!(step(&s), ("mzpeak_convert_filter".to_string(), "mzpeak-convert".to_string()));
        assert!(s.software.is_none());
        let s = FilterStep::plan(&serde_json::Map::new(), &opts);
        assert_eq!(step(&s), ("mzpeak_convert_filter".to_string(), "mzpeak-convert".to_string()));
        assert!(s.software.is_some());
        // A software named like a step id, or a step named like the software, is in the way too.
        let crossed = index(serde_json::json!([{"id": "mzpeak_convert_filter", "version": "1"}]), serde_json::json!([{"id": "mzpeak-convert"}]));
        assert_eq!(step(&plan(&crossed)), ("mzpeak_convert_filter_2".to_string(), "mzpeak-convert_2".to_string()));
    }

    #[test]
    fn historical_faims_rewrite_only_fixes_the_mismatched_pair() {
        use arrow::array::{AsArray, ListArray, StringArray};
        use arrow::datatypes::Schema;

        let params = StructArray::from(vec![
            (Arc::new(Field::new("name", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec!["FAIMS compensation voltage", "SpectrumMill:Discriminant Score"])) as ArrayRef),
            (Arc::new(Field::new("accession", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec!["MS:1001580", "MS:1001580"])) as ArrayRef),
            (Arc::new(Field::new("unit", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec![Some("UO:0000218"), None])) as ArrayRef),
        ]);
        let list = ListArray::new(
            Arc::new(Field::new("element", params.data_type().clone(), false)),
            OffsetBuffer::new(vec![0, 2].into()),
            Arc::new(params),
            None,
        );
        let schema = Arc::new(Schema::new(vec![Field::new("parameters", list.data_type().clone(), false)]));
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(list)]).unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let entry = FileEntry::new("scan-info".to_owned(), EntityType::Spectrum, DataKind::Scans);
        let inspect = |bytes: &[u8]| FooterRepair::inspect_reader(
            ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes)).unwrap(), &entry, false, None).unwrap();

        let repair = inspect(&bytes);
        assert!(repair.repair_faims);
        let rewritten = repair.copy_or_repair(&bytes).unwrap();
        assert!(!inspect(&rewritten).repair_faims);
        let data = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&rewritten)).unwrap()
            .build().unwrap().next().unwrap().unwrap();
        let values = data.column(0).as_list::<i32>().values().as_struct();
        let accessions: Vec<_> = values.column_by_name("accession").unwrap().as_string::<i32>().iter().collect();
        assert_eq!(accessions, [Some("MS:1001581"), Some("MS:1001580")]);
        let units: Vec<_> = values.column_by_name("unit").unwrap().as_string::<i32>().iter().collect();
        assert_eq!(units, [Some("UO:0000218"), None]);
    }

    #[test]
    fn contact_rewrite_restores_legacy_fields_as_parameters_and_refuses_malformed_ones() {
        use serde_json::json;

        let tmp = std::env::temp_dir().join(format!("mzpc-contact-rewrite-{}", std::process::id()));
        let source = tmp.join("unpacked.mzpeak");
        let destination = tmp.join("rewritten.mzpeak");
        std::fs::create_dir_all(&source).unwrap();

        let name = json!({"accession":"MS:1000586", "name":"Kontaktperson", "value":"Ä. Researcher", "unit":null,
            "local_attributes":{"scope":["de", "archive"], "reviewed":true}});
        let organization = json!({"accession":"MS:1000590", "name":"contact organization", "value":"A & B"});
        let other = json!({"accession":null, "name":"role", "value":"PI", "application_extension":["as", "stated"]});
        // Three contacts as 0.19.x wrote them (Draft 6's dedicated fields, a source label under the
        // legacy key) or as the current spec states them (parameters only).
        let input = json!({
            "files": [],
            "metadata": {"file_description": {
                "contents": [], "source_files": [],
                "contacts": [
                    {"contact_affiliation":null, "parameters":[name, other, organization], "untouched":true,
                        "x-mzpeakconverter-legacy-contact-parameters":[{"existing":{"retained":true}}]},
                    {"contact_name":"Other", "contact_affiliation":"A & B", "parameters":[organization],
                        "x-mzpeakconverter-legacy-contact-parameters":[{"field":"contact_name", "attributes":{"name":"Kontakt"}}]},
                    {"contact_name":null, "parameters":[]}
                ]
            }}
        });
        let manifest = source.join("mzpeak_index.json");
        std::fs::write(&manifest, input.to_string()).unwrap();
        run(&source, &destination, &FilterOpts::default()).unwrap();
        let (_, rewritten) = RewriteInput::open(&destination).unwrap();
        assert_eq!(rewritten["metadata"]["file_description"]["contacts"], json!([
            {"parameters":[name, other, organization], "untouched":true,
                "x-mzpeakconverter-legacy-contact-parameters":[{"existing":{"retained":true}}]},
            {"parameters":[{"accession":"MS:1000586", "name":"Kontakt", "unit":null, "value":"Other"}, organization]},
            {"parameters":[]}
        ]));
        let contacts = rewritten["metadata"]["file_description"]["contacts"].to_string();
        assert!(!contacts.contains("contact_name") && !contacts.contains("contact_affiliation"), "{contacts}");
        assert_eq!(contacts.matches("A & B").count(), 2);
        let again = tmp.join("rewritten-again.mzpeak");
        run(&destination, &again, &FilterOpts::default()).unwrap();
        let (_, second) = RewriteInput::open(&again).unwrap();
        assert_eq!(second["metadata"]["file_description"], rewritten["metadata"]["file_description"]);
        let published = std::fs::read(&destination).unwrap();

        for (field, replacement) in [("contact_name", json!(17)), ("contact_affiliation", json!(["A", "B"]))] {
            let mut malformed = input.clone();
            malformed["metadata"]["file_description"]["contacts"][1][field] = replacement;
            std::fs::write(&manifest, malformed.to_string()).unwrap();
            let err = run(&source, &destination, &FilterOpts::default()).unwrap_err();
            assert!(err.to_string().contains("must be a string"), "{err:#}");
            assert_eq!(std::fs::read(&destination).unwrap(), published);
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn filter_preserves_selected_ion_owners_before_parent_fks_collapse() {
        use arrow::array::{AsArray, StringArray};
        use mzdata::prelude::{SpectrumLike, SpectrumSource};

        let tmp = std::env::temp_dir().join(format!("mzpc-ion-owners-{}", std::process::id()));
        let source = tmp.join("unpacked.mzpeak");
        std::fs::create_dir_all(&source).unwrap();
        let entries = [
            FileEntry::new("meta".into(), EntityType::Spectrum, DataKind::Metadata),
            FileEntry::new("precursors".into(), EntityType::Spectrum, DataKind::Precursors),
            FileEntry::new("ions".into(), EntityType::Spectrum, DataKind::SelectedIons),
        ];
        let batch_col = |name, values: ArrayRef| (name, values);
        let write = |name, cols| std::fs::write(source.join(name), parquet(cols, &[])).unwrap();
        write("meta", vec![
            batch_col("index", Arc::new(UInt64Array::from(vec![0, 1, 2, 3, 4, 5]))),
            batch_col("id", Arc::new(StringArray::from(vec!["first", "second", "mixed", "ambiguous", "unique-null", "ambiguous-null"]))),
            batch_col("time", Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]))),
            batch_col("ms_level", Arc::new(UInt8Array::from(vec![1, 1, 2, 2, 2, 2]))),
        ]);
        write("precursors", vec![
            batch_col("source_index", Arc::new(UInt64Array::from(vec![2, 2, 3, 3, 4, 4, 5, 5, 5]))),
            batch_col("precursor_index", Arc::new(UInt64Array::from(vec![Some(0), Some(1), Some(0), Some(0), Some(0), None, Some(0), None, None]))),
        ]);

        for mode in 0..3 {
            let mut entries = entries.clone();
            let foreign = StringArray::from(vec!["foreign"; 11]);
            // Reversed ion key ordering and counts 1 versus 2 defeat row zipping.
            // The latter two ions have one repeated key and no real owner hint.
            let mut cols = vec![
                batch_col("source_index", Arc::new(UInt64Array::from(vec![2, 2, 2, 3, 3, 4, 4, 4, 5, 5, 5]))),
                batch_col("precursor_index", Arc::new(UInt64Array::from(vec![Some(1), Some(0), Some(1), Some(0), Some(0), Some(0), Some(0), None, Some(0), None, None]))),
                batch_col("selected_ion_index", Arc::new(UInt64Array::from_iter_values(0..11))),
                batch_col("selected_ion_mz", Arc::new(Float64Array::from(vec![201.0, 101.0, 202.0, 301.0, 302.0, 401.0, 402.0, 451.0, 501.0, 551.0, 552.0]))),
            ];
            if mode == 1 {
                entries[2].column_mapping.push(MetadataColumn::new(PRECURSOR_ORDINAL_NAME.into(), vec![PRECURSOR_ORDINAL_COLUMN.into()], None));
                // The first hint contradicts its original parent. Once both
                // parents are null, trusting this old value would move the ion.
                cols.push(batch_col(PRECURSOR_ORDINAL_COLUMN, Arc::new(UInt32Array::from(vec![
                    Some(0), Some(0), Some(1), None, Some(99), None, None, None, None, None, None,
                ]))));
            }
            if mode == 2 {
                cols.push(batch_col(PRECURSOR_ORDINAL_COLUMN, Arc::new(foreign.clone())));
                entries[2].column_mapping.push(MetadataColumn::new("Foreign annotations".into(), vec![PRECURSOR_ORDINAL_COLUMN.into()], None));
            }
            write("ions", cols);
            std::fs::write(source.join("mzpeak_index.json"), serde_json::json!({
                "files": entries, "metadata": {}
            }).to_string()).unwrap();

            let destination = tmp.join(format!("filtered-{mode}.mzpeak"));
            run(&source, &destination, &FilterOpts { ms_levels: vec![2], ..Default::default() }).unwrap();
            let (mut archive, index) = RewriteInput::open(&destination).unwrap();
            let entry = index_file_entries(&index).unwrap().remove("ions").unwrap();
            let ordinal = &entry.column_mapping.iter().find(|c| is_precursor_ordinal_mapping(c)).unwrap().path[0];
            assert_eq!(ordinal, &if mode == 2 { format!("{PRECURSOR_ORDINAL_COLUMN}_2") } else { PRECURSOR_ORDINAL_COLUMN.into() });
            let data = archive.read("ions").unwrap();
            let batch = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&data)).unwrap()
                .build().unwrap().next().unwrap().unwrap();
            assert_eq!(batch.column_by_name("precursor_index").unwrap().null_count(), 11);
            let owners = batch.column_by_name(ordinal).unwrap().as_primitive::<arrow::datatypes::UInt32Type>();
            assert_eq!(owners.iter().collect::<Vec<_>>(), [Some(1), Some(0), Some(1), None, None, Some(0), Some(0), Some(1), Some(0), None, None]);
            let stable = batch.column_by_name("selected_ion_index").unwrap().as_primitive::<arrow::datatypes::UInt64Type>();
            assert_eq!(stable.values().as_ref(), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);

            if mode == 2 {
                assert_eq!(batch.column_by_name(PRECURSOR_ORDINAL_COLUMN).unwrap().as_any().downcast_ref::<StringArray>(), Some(&foreign));
                assert!(entry.column_mapping.iter().any(|c| c.name == "Foreign annotations" && c.path == [PRECURSOR_ORDINAL_COLUMN]));
            }

            let mut reader = MzPeakReader::new(&destination).unwrap();
            let spectrum = reader.get_spectrum_by_id("mixed").expect("kept MS2");
            let precursors = &spectrum.description().precursor;
            let groups: Vec<Vec<_>> = precursors.iter().map(|p| p.ions.iter().map(|i| i.mz).collect()).collect();
            assert_eq!(groups, [vec![101.0], vec![201.0, 202.0]]);
            assert!(precursors.iter().all(|p| p.precursor_id.is_none()));
            let spectrum = reader.get_spectrum_by_id("unique-null").expect("kept MS2 with original null parent");
            let groups: Vec<Vec<_>> = spectrum.description().precursor.iter()
                .map(|p| p.ions.iter().map(|i| i.mz).collect()).collect();
            assert_eq!(groups, [vec![401.0, 402.0], vec![451.0]]);
            let mzml = tmp.join(format!("filtered-{mode}.mzML"));
            crate::filter_mzpeak_to_mzml(&destination, &mzml, &FilterOpts::default()).unwrap();
            let xml = std::fs::read_to_string(mzml).unwrap();
            let start = xml.find(r#"<precursorList count="2">"#).unwrap();
            let first_two: Vec<_> = xml[start..].split("</precursor>").take(2).collect();
            assert!(first_two[0].contains(r#"selectedIonList count="1""#) && first_two[0].contains(r#"value="101""#));
            assert!(first_two[1].contains(r#"selectedIonList count="2""#) && first_two[1].contains(r#"value="201""#) && first_two[1].contains(r#"value="202""#));
        }
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// The kept indices, renumbered: a kept entity's new index is its rank, nothing else maps, and
    /// only a leading run 0..n-1 is left as it is.
    #[test]
    fn renumbering_gives_each_kept_index_its_rank() {
        let r = Renumber::new([7u64, 2, 9, 2]);
        assert_eq!([2, 7, 9, 3].map(|old| r.get(old)), [Some(0), Some(1), Some(2), None]);
        assert!(!r.is_identity());
        assert!(Renumber::new([0u64, 1, 2]).is_identity());
        assert!(Renumber::default().is_identity());
    }

    /// A secondary's references follow the renumbering: a kept parent's new index, null (index and id)
    /// for a parent that was filtered out, a `precursor_id` or `spectrum_reference` naming a
    /// filtered-out spectrum nulled, and an id the archive cannot resolve kept. The source's
    /// `scan_index` restarts at 0.
    #[test]
    fn a_secondary_follows_the_renumbering() {
        let ids = |v: Vec<Option<&str>>| Arc::new(arrow::array::LargeStringArray::from(v)) as ArrayRef;
        let bytes = parquet(
            vec![
                ("source_index", Arc::new(UInt64Array::from(vec![3u64, 5, 6, 7, 7])) as ArrayRef),
                ("scan_index", Arc::new(UInt64Array::from(vec![3u64, 5, 6, 7, 8])) as ArrayRef),
                ("precursor_index", Arc::new(UInt64Array::from(vec![Some(2u64), Some(3), Some(5), None, None])) as ArrayRef),
                ("precursor_id", ids(vec![Some("s2"), Some("s3"), Some("s5"), Some("USI:elsewhere"), Some("s6")])),
                ("spectrum_reference", ids(vec![None, Some("s2"), Some("s3"), Some("other run"), None])),
            ],
            &[],
        );
        // Spectra 3, 5 and 7 are kept (new 0, 1 and 2); 2 and 6 were filtered out.
        let spectra = Survivors {
            kept: Renumber::new([3u64, 5, 7]),
            total: 8,
            dangling: 0,
            dropped_ids: ["s2", "s6"].map(String::from).into(),
        };
        let fe = FileEntry::new("spectra_metadata_precursors.parquet".to_string(), EntityType::Spectrum, DataKind::Precursors);
        let out = process_parquet(&fe.name, &bytes, classify_facet(&bytes, &fe).unwrap(), Some(&spectra), &FilterOpts::default(), None, None, &FooterRepair::default(), None).unwrap();
        let t = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&out)).unwrap().build().unwrap().next().unwrap().unwrap();
        let u64s = |name: &str| to_u64(t.column_by_name(name).unwrap()).unwrap().iter().collect::<Vec<_>>();
        let strs = |name: &str| {
            let c = t.column_by_name(name).unwrap().as_any().downcast_ref::<arrow::array::LargeStringArray>().unwrap().clone();
            c.iter().map(|v| v.map(str::to_string)).collect::<Vec<_>>()
        };
        assert_eq!(u64s("source_index"), [Some(0), Some(1), Some(2), Some(2)]);
        assert_eq!(u64s("scan_index"), [Some(0), Some(1), Some(2), Some(3)]);
        assert_eq!(u64s("precursor_index"), [None, Some(0), None, None]);
        assert_eq!(strs("precursor_id"), [None, Some("s3".into()), Some("USI:elsewhere".into()), None]);
        assert_eq!(strs("spectrum_reference"), [None, None, Some("other run".into()), None]);
    }

    /// Draft 6: a spectrum `id` stored as `string` is the `large_string` id. Read as `large_string`
    /// only, a third-party archive's ids were never known, so no dropped spectrum was: a
    /// `spectrum_reference` naming one survived `--ms-level`. A non-string id is refused.
    #[test]
    fn survivors_read_spectrum_ids_of_either_offset_width() {
        let meta = |ids: ArrayRef| {
            let levels = Arc::new(UInt8Array::from(vec![1u8, 2, 1])) as ArrayRef;
            parquet(vec![("index", Arc::new(UInt64Array::from(vec![0u64, 1, 2])) as ArrayRef), ("id", ids), ("ms_level", levels)], &[])
        };
        let opts = FilterOpts { ms_levels: vec![2], ..Default::default() };
        let survivors = |bytes: &[u8]| compute_survivors(ParquetRecordBatchReaderBuilder::try_new(bytes_of(bytes)).unwrap(), &opts);
        let small = survivors(&meta(Arc::new(arrow::array::StringArray::from(vec!["s0", "s1", "s2"])))).unwrap();
        let large = survivors(&meta(Arc::new(arrow::array::LargeStringArray::from(vec!["s0", "s1", "s2"])))).unwrap();
        assert_eq!(small.dropped_ids, ["s0", "s2"].map(String::from).into());
        assert_eq!(small.dropped_ids, large.dropped_ids);
        assert!(survivors(&meta(Arc::new(UInt64Array::from(vec![0u64, 1, 2])))).is_err(), "an integer id is not a string");

        // Through the rewrite: the reference to a dropped spectrum is nulled, in its own `string` type.
        let refs = Arc::new(arrow::array::StringArray::from(vec![Some("s0"), Some("s1")])) as ArrayRef;
        let bytes = parquet(vec![("source_index", Arc::new(UInt64Array::from(vec![1u64, 1])) as ArrayRef), ("spectrum_reference", refs)], &[]);
        let fe = FileEntry::new("spectra_metadata_scans.parquet".to_string(), EntityType::Spectrum, DataKind::Scans);
        let out = process_parquet(&fe.name, &bytes, classify_facet(&bytes, &fe).unwrap(), Some(&small), &FilterOpts::default(), None, None, &FooterRepair::default(), None).unwrap();
        let t = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&out)).unwrap().build().unwrap().next().unwrap().unwrap();
        let refs = t.column_by_name("spectrum_reference").unwrap().as_any().downcast_ref::<arrow::array::StringArray>().expect("kept as string").clone();
        assert_eq!(refs.iter().collect::<Vec<_>>(), [None, Some("s1")]);
    }

    /// Mass spectrum filtering leaves chromatogram parent references intact.
    #[test]
    fn a_chromatogram_precursor_keeps_its_chromatogram_reference() {
        let bytes = parquet(
            vec![
                ("source_index", Arc::new(UInt64Array::from(vec![0u64, 1, 2])) as ArrayRef),
                ("precursor_index", Arc::new(UInt64Array::from(vec![Some(2u64), Some(5), None])) as ArrayRef),
                ("precursor_id", Arc::new(arrow::array::LargeStringArray::from(vec!["s2", "s5", "s6"])) as ArrayRef),
            ],
            &[],
        );
        let spectra = Survivors { kept: Renumber::new([3u64, 5]), total: 7, dangling: 0, dropped_ids: ["s2", "s6"].map(String::from).into() };
        let fe = FileEntry::new("chromatograms_metadata_precursors.parquet".to_string(), EntityType::Chromatogram, DataKind::Precursors);
        let out = process_parquet(&fe.name, &bytes, classify_facet(&bytes, &fe).unwrap(), Some(&spectra), &FilterOpts::default(), None, None, &FooterRepair::default(), None).unwrap();
        let t = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&out)).unwrap().build().unwrap().next().unwrap().unwrap();
        let u64s = |name: &str| to_u64(t.column_by_name(name).unwrap()).unwrap().iter().collect::<Vec<_>>();
        let ids = t.column_by_name("precursor_id").unwrap().as_any().downcast_ref::<arrow::array::LargeStringArray>().unwrap().clone();
        assert_eq!(u64s("source_index"), [Some(0), Some(1), Some(2)]);
        assert_eq!(u64s("precursor_index"), [Some(2), Some(5), None]);
        assert_eq!(ids.iter().collect::<Vec<_>>(), [Some("s2"), Some("s5"), Some("s6")]);
    }

    /// The `encoding_prescan` block names the spectrum that ended the int32 intensities by its new
    /// index, null when it was filtered out, and is left as it is when nothing was renumbered.
    #[test]
    fn the_prescan_block_follows_the_renumbering() {
        let block = serde_json::json!({"chosen": {"intensity": "f32"}, "int32_fallback": {"spectrum_index": 70, "intensity": "f32"}});
        let survivors = |kept: &[u64]| Survivors { kept: Renumber::new(kept.iter().copied()), total: 300, dangling: 0, dropped_ids: HashSet::new() };
        let fallback = |spectra: Option<&Survivors>| renumber_prescan_block(&block, spectra)["int32_fallback"]["spectrum_index"].clone();
        assert_eq!(fallback(Some(&survivors(&(50..300).collect::<Vec<_>>()))), serde_json::json!(20));
        assert_eq!(fallback(Some(&survivors(&[1, 2, 3]))), serde_json::Value::Null);
        assert_eq!(fallback(None), serde_json::json!(70));
        let without = serde_json::json!({"chosen": {"intensity": "int32"}});
        assert_eq!(renumber_prescan_block(&without, Some(&survivors(&[1]))), without, "a block with no fallback is carried as it is");
    }

    #[test]
    fn legacy_signal_footer_and_page_indexes_upgrade_without_changing_rows() {
        let points = StructArray::from(vec![
            (Arc::new(Field::new("spectrum_index", DataType::UInt64, false)), Arc::new(UInt64Array::from(vec![0, 0])) as ArrayRef),
            (Arc::new(Field::new("mz", DataType::Float64, false)), Arc::new(Float64Array::from(vec![100.25, 125.5])) as ArrayRef),
        ]);
        let batch = RecordBatch::try_from_iter(vec![("point", Arc::new(points) as ArrayRef)]).unwrap();
        let index = serde_json::json!({"prefix": "point", "entries": [{
            "path": "point.mz", "array_type": "MS:1000514", "array_name": "m/z array",
            "context": "spectrum", "data_type": "MS:1000523", "buffer_format": "point",
            "sorting_rank": 0, "unit": "MS:1000040",
        }]}).to_string();
        let props = WriterProperties::builder().set_statistics_enabled(parquet::file::properties::EnabledStatistics::Chunk)
            .set_key_value_metadata(Some(vec![KeyValue::new("spectrum_array_index".to_string(), index)])).build();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let original = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes)).unwrap();
        let entry = FileEntry::new("legacy".into(), EntityType::Spectrum, DataKind::DataArray);
        let repair = FooterRepair::inspect(original.schema(), original.metadata(), &entry).unwrap();
        assert!(repair.missing_indexes && repair.array_index.is_some());
        let upgraded = repair.copy_or_repair(&bytes).unwrap();
        let upgraded = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&upgraded)).unwrap();
        assert!(!FooterRepair::inspect(upgraded.schema(), upgraded.metadata(), &entry).unwrap().needed());
        let index = axis_index(upgraded.metadata(), "spectrum_array_index").unwrap().unwrap();
        assert_eq!(index["entries"][0]["path"], "point.spectrum_index");
        assert_eq!(index["entries"][0]["array_type"], "MS:1003870");
        assert_eq!(index["entries"][1]["sorting_rank"], 1);
        let output = upgraded.build().unwrap().next().unwrap().unwrap();
        assert_eq!(batch.columns(), output.columns());
    }

    #[test]
    fn historical_square_root_rewrite_only_repairs_provenanced_primary_bounds() {
        use arrow::array::{AsArray, Float32Array, ListArray, StringArray};
        use arrow::datatypes::{Float64Type, UInt32Type};

        let field = |name: &str, array: ArrayRef| {
            (Arc::new(Field::new(name, array.data_type().clone(), true)), array)
        };
        let grid = |coefficients: &[f64]| {
            let params = ListArray::from_iter_primitive::<Float64Type, _, _>([
                Some(coefficients.iter().copied().map(Some)),
            ]);
            let indices = ListArray::from_iter_primitive::<UInt32Type, _, _>([
                Some([Some(0), Some(2), Some(2)]),
            ]);
            StructArray::from(vec![
                field("grid_type", Arc::new(StringArray::from(vec!["MS:1003825"]))),
                field("parameters", Arc::new(params)),
                field("indices", Arc::new(indices)),
            ])
        };
        let facet = |lo: f64, hi: f64, coefficients: &[f64], f32_bounds: bool| {
            let bound = |value| {
                if f32_bounds {
                    Arc::new(Float32Array::from(vec![value as f32])) as ArrayRef
                } else {
                    Arc::new(Float64Array::from(vec![value])) as ArrayRef
                }
            };
            let data = StructArray::from(vec![
                field("spectrum_index", Arc::new(UInt64Array::from(vec![0]))),
                field("lower", bound(lo)),
                field("upper", bound(hi)),
                field("method", Arc::new(StringArray::from(vec!["MS:1003826"]))),
                field("coordinates", Arc::new(ListArray::from_iter_primitive::<Float64Type, _, _>([None::<Vec<Option<f64>>>]))),
                field("renamed_primary", Arc::new(grid(coefficients))),
                field("keep_secondary", Arc::new(grid(&[0.5, 0.01]))),
            ]);
            let entries: Vec<_> = [
                ("chunk.lower", "chunk_start", "MS:1000514"),
                ("chunk.upper", "chunk_end", "MS:1000514"),
                ("chunk.method", "chunk_encoding", "MS:1000514"),
                ("chunk.coordinates", "chunk_values", "MS:1000514"),
                ("chunk.renamed_primary", "chunk_transform", "MS:1000514"),
                ("chunk.keep_secondary", "chunk_secondary", "MS:1003008"),
            ].into_iter().map(|(path, role, term)| serde_json::json!({
                "path": path, "buffer_format": role, "array_type": term,
                "buffer_priority": "primary", "transform": "MS:1003826",
            })).collect();
            let index = serde_json::json!({"prefix": "chunk", "entries": entries}).to_string();
            parquet(vec![("chunk", Arc::new(data))], &[("spectrum_array_index", &index)])
        };
        let versioned = |version: &str| serde_json::json!({
            "metadata": {
                "run": {"default_data_processing_id": "convert"},
                "software_list": [{"id": "mzpeak-convert", "version": version, "parameters":[{"accession":"MS:1000799","value":"mzpeak-convert"}]}],
                "data_processing_method_list": [
                    {"id":"convert", "methods": [
                        {"software_id":"mzpeak-convert", "parameters":[{"accession":"MS:1000530"}]}
                    ]}
                ]
            }
        });
        assert!(historical_scale_writer(&versioned("0.17.2")));
        assert!(!historical_scale_writer(&versioned("0.19.0-rc.1")));
        assert!(!historical_scale_writer(&serde_json::json!({})));
        let mut mislabeled = versioned("0.17.2");
        mislabeled["metadata"]["software_list"][0]["parameters"][0]["value"] = serde_json::json!("other");
        assert!(!historical_scale_writer(&mislabeled));
        let mut ambiguous = versioned("0.17.2");
        let methods = ambiguous["metadata"]["data_processing_method_list"][0]["methods"].as_array_mut().unwrap();
        methods.push(serde_json::json!({"software_id":"third_party", "parameters":[{"accession":"MS:1000530"}]}));
        assert!(!historical_scale_writer(&ambiguous));

        let entry = FileEntry::new("profile".into(), EntityType::Spectrum, DataKind::DataArray);
        let inspect = |data: &[u8], allowed| FooterRepair::inspect_reader(
            ParquetRecordBatchReaderBuilder::try_new(bytes_of(data)).unwrap(), &entry, allowed, None);
        let correctly_scaled_end = (0.5_f64 + 4.0 * 0.01).powi(2) / 0.0005;
        let legacy = [0.5, 0.01];
        let explicit = [0.5, 0.01, 0.0005];
        let source = facet(500.0, correctly_scaled_end, &legacy, false);
        assert!(inspect(&source, false).is_err());
        let inconsistent = facet(500.0, correctly_scaled_end + 1.0, &legacy, false);
        assert!(inspect(&inconsistent, true).is_err());
        // Bounds in a complete grid are redundant. Older writers stored the acquisition
        // endpoints before fitting, so the rewrite can reconcile them without touching the grid.
        for (f32_bounds, residual) in [(true, 0.0), (true, 1e-6), (false, 1e-6)] {
            let nominal = facet(500.0 * (1.0 + residual), correctly_scaled_end * (1.0 - residual), &explicit, f32_bounds);
            let state = inspect(&nominal, false).unwrap();
            assert_eq!(state.open_grid.is_some(), residual != 0.0);
            let rewritten = state.copy_or_repair(&nominal).unwrap();
            let read = |data: &[u8]| ParquetRecordBatchReaderBuilder::try_new(bytes_of(data))
                .unwrap().build().unwrap().next().unwrap().unwrap();
            assert_eq!(read(&facet(500.0, correctly_scaled_end, &explicit, f32_bounds)).columns(),
                read(&rewritten).columns());
            assert!(!state.scale_applied.get());
        }
        let actual = [8.433892163656457_f64, 9.162734090609366e-5];
        let actual_end = (actual[0] + 4.0 * actual[1]).powi(2);
        let coarse_fit = facet(71.127839441, actual_end, &actual, false);
        let state = inspect(&coarse_fit, false).unwrap();
        assert!(state.open_grid.is_some());
        let normalized = state.copy_or_repair(&coarse_fit).unwrap();
        let read = |data: &[u8]| ParquetRecordBatchReaderBuilder::try_new(bytes_of(data))
            .unwrap().build().unwrap().next().unwrap().unwrap();
        assert_eq!(read(&normalized).columns(),
            read(&facet(actual[0].powi(2), actual_end, &actual, false)).columns());
        assert!(inspect(&normalized, false).unwrap().open_grid.is_none());

        let loose_legacy_bounds = facet(500.0 * (1.0 + 1e-6), correctly_scaled_end, &legacy, false);
        assert!(inspect(&loose_legacy_bounds, true).is_err());
        let gross_disagreement = facet(500.0, correctly_scaled_end * 2.0, &explicit, false);
        assert!(inspect(&gross_disagreement, false).is_err());

        let tmp = std::env::temp_dir().join(format!("mzpc-legacy-grid-{}", std::process::id()));
        let input = tmp.join("unpacked.mzpeak");
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(input.join(&entry.name), &inconsistent).unwrap();
        let mut index = versioned("0.17.2");
        index["files"] = serde_json::to_value([&entry]).unwrap();
        std::fs::write(input.join("mzpeak_index.json"), index.to_string()).unwrap();
        let destination = tmp.join("output.mzpeak");
        std::fs::write(&destination, b"existing output").unwrap();
        let error = run(&input, &destination, &FilterOpts::default()).unwrap_err();
        assert!(format!("{error:#}").contains("square-root m/z grid disagrees"));
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing output");
        assert!(!destination.with_extension("mzpeak.tmp").exists());
        std::fs::remove_dir_all(&tmp).unwrap();

        let repair = inspect(&source, true).unwrap();
        assert!(repair.open_grid.is_some());
        let rewritten = repair.copy_or_repair(&source).unwrap();
        assert!(inspect(&rewritten, false).unwrap().open_grid.is_none());
        let read = |data: &[u8]| ParquetRecordBatchReaderBuilder::try_new(bytes_of(data))
            .unwrap().build().unwrap().next().unwrap().unwrap();
        let before = read(&source);
        let after = read(&rewritten);
        let old = before.column(0).as_struct();
        let new = after.column(0).as_struct();
        for (child, left) in old.column_names().iter().zip(old.columns()) {
            if *child != "renamed_primary" {
                assert_eq!(Some(left), new.column_by_name(child));
            }
        }
        let primary = new.column_by_name("renamed_primary").unwrap().as_struct();
        let params = primary.column_by_name("parameters").unwrap().as_list::<i32>().value(0);
        assert_eq!(params.as_primitive::<Float64Type>().values().as_ref(), &[0.5, 0.01, 0.0005]);
    }

    #[test]
    fn legacy_bruker_grid_upgrade_keeps_coefficients_and_refuses_ambiguous_rows() {
        use arrow::datatypes::{Float64Type, UInt32Type};
        let facet = |coefficients: Vec<f64>, hi: Option<f64>, encoding: Option<&str>| {
            let params = LargeListArray::from_iter_primitive::<Float64Type, _, _>([
                Some(coefficients.into_iter().map(Some).collect::<Vec<_>>())
            ]);
            let indices = LargeListArray::from_iter_primitive::<UInt32Type, _, _>([
                Some(vec![Some(12), Some(2)])
            ]);
            let as_field = |name: &str, array: ArrayRef| (Arc::new(Field::new(name, array.data_type().clone(), true)), array);
            let grid = StructArray::from(vec![
                as_field("grid_type", Arc::new(arrow::array::LargeStringArray::from(vec!["MS:9999002"]))),
                as_field("parameters", Arc::new(params)),
                as_field("indices", Arc::new(indices)),
            ]);
            let values = LargeListArray::from_iter_primitive::<Float64Type, _, _>([None::<Vec<Option<f64>>>]);
            let data = StructArray::from(vec![
                as_field("spectrum_index", Arc::new(UInt64Array::from(vec![0]))),
                as_field("lower", Arc::new(Float64Array::from(vec![100.0]))),
                as_field("upper", Arc::new(Float64Array::from(vec![hi]))),
                as_field("method", Arc::new(arrow::array::LargeStringArray::from(vec![encoding]))),
                as_field("coordinates", Arc::new(values)),
                as_field("grid", Arc::new(grid)),
            ]);
            let entries: Vec<_> = [
                ("chunk.lower", "chunk_start"), ("chunk.upper", "chunk_end"), ("chunk.method", "chunk_encoding"),
                ("chunk.coordinates", "chunk_values"), ("chunk.grid", "chunk_transform")
            ].into_iter().map(|(path, role)| serde_json::json!({
                "path": path, "buffer_format": role, "array_type": "MS:1000514", "context": "spectrum",
                "data_type": "MS:1000523", "array_name": "m/z array",
            })).collect();
            let index = serde_json::json!({"prefix": "chunk", "entries": entries}).to_string();
            parquet(vec![("chunk", Arc::new(data))], &[("spectrum_array_index", &index)])
        };
        let entry = FileEntry::new("profile".into(), EntityType::Spectrum, DataKind::DataArray);
        let coefficients = vec![4.0, 3.0, 0.0, 0.0, 0.0, 0.25, 1.0];
        let codec = Some("MS:1003826");
        for (params, hi, encoded) in [
            (vec![5.0; 6], Some(130.0), codec),
            (coefficients.clone(), None, codec),
            (coefficients.clone(), Some(130.0), None),
            (coefficients.clone(), Some(130.0), Some("MS:1000576")),
        ] {
            let bytes = facet(params, hi, encoded);
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&bytes)).unwrap();
            assert!(FooterRepair::inspect_reader(builder, &entry, false, None).is_err());
        }
        let original = facet(coefficients, Some(130.0), codec);
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&original)).unwrap();
        let before = builder.build().unwrap().next().unwrap().unwrap();
        let repair = FooterRepair::inspect_reader(
            ParquetRecordBatchReaderBuilder::try_new(bytes_of(&original)).unwrap(), &entry, false, None).unwrap();
        assert!(repair.migrate_grid);
        let upgraded = repair.copy_or_repair(&original).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes_of(&upgraded)).unwrap();
        let after = builder.build().unwrap().next().unwrap().unwrap();
        let grid = |b: &RecordBatch| struct_col(b, "chunk").unwrap().column_by_name("grid").unwrap()
            .as_any().downcast_ref::<StructArray>().unwrap().clone();
        let (before, after) = (grid(&before), grid(&after));
        let kind = AnyCURIEArray::try_from(after.column_by_name("grid_type").unwrap()).unwrap();
        assert_eq!(kind.value(0), Some(mzdata::curie!(MS:1004031)));
        assert_eq!(after.column_by_name("parameters"), before.column_by_name("parameters"));
        assert_eq!(after.column_by_name("indices"), before.column_by_name("indices"));
    }

    #[test]
    fn chromatogram_filter_uses_the_array_index_path_and_unit() {
        let data = StructArray::from(vec![
            (Arc::new(Field::new("chromatogram_index", DataType::UInt64, false)), Arc::new(UInt64Array::from(vec![0, 0])) as ArrayRef),
            (Arc::new(Field::new("time", DataType::Float64, false)), Arc::new(Float64Array::from(vec![600.0, 605.0])) as ArrayRef),
            (Arc::new(Field::new("acquisition_time", DataType::Float64, false)), Arc::new(Float64Array::from(vec![10.0, 60.0])) as ArrayRef),
        ]);
        let index = serde_json::json!({"prefix": "point", "entries": [{
            "path": "point.acquisition_time", "array_type": "MS:1000595",
            "buffer_format": "point", "unit": "UO:0000010"
        }]}).to_string();
        let bytes = parquet(vec![("point", Arc::new(data))], &[("chromatogram_array_index", &index)]);
        let rt = (0.9, 1.1);
        let kept = chromatogram_kept_points(&bytes, rt).unwrap().unwrap();
        assert_eq!(kept[&0], [false, true]);
        let trimmed = process_parquet("trace", &bytes, Facet::ChromatogramData("point".into()), None,
            &FilterOpts { rt: Some(rt), ..Default::default() }, Some(&kept), None, &FooterRepair::default(), None).unwrap();
        assert_eq!(parquet_row_count(&trimmed).unwrap(), 1);
    }

    /// #20 review: the refreshed `number_of_data_points` keeps the column's type; a UInt64 array under
    /// an Int64 field failed the re-encode.
    #[test]
    fn refreshed_point_counts_keep_the_column_type() {
        let batch = RecordBatch::try_from_iter(vec![
            ("index", Arc::new(UInt64Array::from(vec![0u64, 1])) as ArrayRef),
            ("number_of_data_points", Arc::new(arrow::array::Int64Array::from(vec![3i64, 3])) as ArrayRef),
        ])
        .unwrap();
        let out = refresh_chrom_point_counts(&batch, &HashMap::from([(0u64, vec![true, false, false])])).unwrap();
        let n = out.column_by_name("number_of_data_points").unwrap();
        assert_eq!(n.as_any().downcast_ref::<arrow::array::Int64Array>().map(|a| a.values().to_vec()), Some(vec![1, 0]));
    }

    /// #20 review: only a proprietary spectrum or chromatogram facet is droppable; a kind this build
    /// does not know and the chromatogram metadata and data are core; wavelength facets are not.
    #[test]
    fn core_facets_are_the_non_proprietary_spectrum_and_chromatogram_facets() {
        let fe = |entity, kind| FileEntry::new("f.parquet".to_string(), entity, kind);
        assert!(is_core_facet(&fe(EntityType::Spectrum, DataKind::Other("future".into()))));
        assert!(is_core_facet(&fe(EntityType::Chromatogram, DataKind::Metadata)));
        assert!(is_core_facet(&fe(EntityType::Chromatogram, DataKind::DataArray)));
        assert!(!is_core_facet(&fe(EntityType::Spectrum, DataKind::Proprietary)));
        assert!(!is_core_facet(&fe(EntityType::WavelengthSpectrum, DataKind::DataArray)));
    }

    /// Issue #1, decision D2: a rewrite writes no entity count on a secondary and does not carry over
    /// the run total an older archive stamped there, on spectrum and chromatogram secondaries alike.
    #[test]
    fn rewrite_leaves_no_entity_count_on_secondaries() {
        let source_index: ArrayRef = Arc::new(UInt64Array::from(vec![0u64, 2]));
        let survivors = Survivors { kept: Renumber::new([2]), total: 3, dangling: 0, dropped_ids: HashSet::new() };
        for (name, entity, kind, key) in [
            ("spectra_metadata_precursors.parquet", EntityType::Spectrum, DataKind::Precursors, "spectrum_count"),
            ("chromatograms_metadata_precursors.parquet", EntityType::Chromatogram, DataKind::Precursors, "chromatogram_count"),
        ] {
            let bytes = parquet(vec![("source_index", source_index.clone())], &[(key, "4")]);
            let fe = FileEntry::new(name.to_string(), entity, kind);
            let class = classify_facet(&bytes, &fe).unwrap();
            let out = process_parquet(name, &bytes, class, Some(&survivors), &FilterOpts::default(), None, None, &FooterRepair::default(), None).unwrap();
            assert!(!footer_keys(&out).iter().any(|k| k.ends_with("_count")), "{name}: {:?}", footer_keys(&out));
        }
    }
}
