//! `--mz`: keep only the points of each spectrum whose m/z lies in a range (the `.mzpeak → .mzpeak`
//! lane, [`crate::filter`]).
//!
//! **Which points stay** is decided on the m/z the archive's reader returns ([`plan`]): every spectrum
//! the run keeps (after `--rt` / `--ms-level`) that has a range is read through the vendored reader,
//! so a zero-run marker is judged by the m/z the reader reconstructs for it from the spectrum's delta
//! model, a TOF grid by its reconstructed m/z, and a 32-bit m/z by its 32-bit value. The plan holds,
//! per spectrum and signal facet, the kept point positions in stored order and the TIC, base peak and
//! observed m/z range over the kept points.
//!
//! **The facets are then cut by position** ([`Cutter`]), independent of Parquet batch boundaries:
//!
//! * **point layout:** the rows of points outside the range are left out. A kept point whose m/z the
//!   writer nulled as a zero-run marker gets the m/z the reader reconstructed for it written out, so
//!   the reader returns the same value from the cut spectrum (its neighbours have changed).
//! * **chunked layout:** a chunk row whose points all stay is copied as it is, one with none is left
//!   out. A row the cut crosses is encoded again with the row's own encoding:
//!   - `basic` / `delta` without null markers and one contiguous run: the stored values of the kept
//!     points are taken as they are and the first kept point becomes the start (delta decoding adds
//!     the same differences up from the same value: bit for bit);
//!   - otherwise (null markers, a run that is not contiguous): the kept points' values as the reader
//!     decodes them (markers filled in from the delta model) are encoded by the writer's own encoder
//!     ([`ChunkingStrategy::encode_arrow`]) and decoded again to check them;
//!   - numpress-linear: the kept values are compressed with the chunk's own fixed point, which gives
//!     them back bit for bit; where that fixed point cannot encode the run, the codec's choice for the
//!     kept values is used, accepted only within the source chunk's own error bound
//!     ([`crate::fidelity::numpress_bound`] at the source's fixed point) and recorded;
//!   - grid: the kept points' grid indices, re-delta-coded under the row's model.
//!
//!   Every per-point column beside the m/z — intensity (any of several intensity columns), ion
//!   mobility, a secondary grid, a numpress-SLOF / -PIC byte column (decoded, cut, encoded again and
//!   checked) — is cut to the same points.
//!
//! [`refresh_metadata`] writes what the cut changed into `spectra_metadata`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, Float64Array, GenericListArray, LargeListArray, LargeListBuilder,
    OffsetSizeTrait, PrimitiveArray, StructArray, UInt8Array, UInt8Builder, UInt32Array, UInt64Array,
};
use arrow::buffer::{NullBuffer, OffsetBuffer};
use arrow::compute::filter_record_batch;
use arrow::datatypes::{DataType, Float32Type, Float64Type};
use arrow::record_batch::RecordBatch;
use parquet::file::metadata::ParquetMetaData;

use mzdata::prelude::ByteArrayView;
use mzdata::spectrum::ArrayType;
use mzpeak_prototyping::chunk_series::{ChunkingStrategy, DELTA_ENCODE, GRID_ENCODING, NO_COMPRESSION, NUMPRESS_LINEAR};
use mzpeak_prototyping::filter::RegressionDeltaModel;
use mzpeak_prototyping::grid::{GridEncoding, GridModelLike};
use mzpeak_prototyping::reader::visitor::AnyCURIEArray;

/// The `transformations` entry of an archive whose spectra lost points to `--mz`.
pub const TRANSFORMATION: &str = "mz-range-filter";

const MZ_ARRAY: &str = "MS:1000514";

/// `--mz MIN-MAX` (every MS level) and `--mz LEVEL:MIN-MAX` (that level, overriding the general one).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MzRanges {
    pub all: Option<(f64, f64)>,
    pub levels: BTreeMap<u8, (f64, f64)>,
}

/// Split `MIN-MAX` at the `-` between the two bounds: not a sign at the start (an open lower bound,
/// `-500`) and not the sign of an exponent (`1e-3-500`).
fn split_range(range: &str) -> Option<(&str, &str)> {
    let bytes = range.as_bytes();
    (0..bytes.len()).find(|&i| bytes[i] == b'-' && (i == 0 || !matches!(bytes[i - 1], b'e' | b'E'))).map(|i| (&range[..i], &range[i + 1..]))
}

impl MzRanges {
    /// Parse every `--mz` argument. `None` when there is none.
    pub fn parse(args: &[String]) -> Result<Option<Self>> {
        if args.is_empty() {
            return Ok(None);
        }
        let mut out = Self::default();
        for arg in args {
            let (level, range) = match arg.split_once(':') {
                Some((level, range)) => {
                    let level: u8 = level.trim().parse().with_context(|| {
                        format!("--mz {arg:?}: the level before `:` must be an MS level (1-255)")
                    })?;
                    if level == 0 {
                        bail!("--mz {arg:?}: MS levels start at 1");
                    }
                    (Some(level), range)
                }
                None => (None, arg.as_str()),
            };
            let (a, b) = split_range(range.trim())
                .ok_or_else(|| anyhow!("--mz expects MIN-MAX or LEVEL:MIN-MAX (e.g. 400-1200, 2:100-2000); got {arg:?}"))?;
            let bound = |s: &str, open: f64, which: &str| -> Result<f64> {
                if s.trim().is_empty() {
                    return Ok(open);
                }
                let v: f64 = s.trim().parse().with_context(|| format!("parsing the --mz {which} bound {s:?} of {arg:?}"))?;
                if !v.is_finite() || v < 0.0 {
                    bail!("--mz {arg:?}: the {which} bound must be a finite m/z of at least 0");
                }
                Ok(v)
            };
            let (lo, hi) = (bound(a, 0.0, "lower")?, bound(b, f64::INFINITY, "upper")?);
            if lo > hi {
                bail!("--mz {arg:?}: the lower bound {lo} exceeds the upper bound {hi}");
            }
            match level {
                None if out.all.is_some() => bail!("--mz without a level was given twice; give one general range, and LEVEL:MIN-MAX for the levels that differ"),
                None => out.all = Some((lo, hi)),
                Some(level) if out.levels.contains_key(&level) => bail!("--mz {level}:… was given twice"),
                Some(level) => {
                    out.levels.insert(level, (lo, hi));
                }
            }
        }
        Ok(Some(out))
    }

    /// The range for a spectrum of MS level `level`: its own, else the general one. `None` keeps the
    /// spectrum whole.
    pub fn range_for(&self, level: Option<u8>) -> Option<(f64, f64)> {
        level.and_then(|l| self.levels.get(&l).copied()).or(self.all)
    }

    /// `400-1200, ms2=100-2000`, for the processing entry.
    pub fn describe(&self) -> String {
        let fmt = |(a, b): (f64, f64)| format!("{a}-{b}");
        let mut parts: Vec<String> = self.all.map(fmt).into_iter().collect();
        parts.extend(self.levels.iter().map(|(l, r)| format!("ms{l}={}", fmt(*r))));
        parts.join(", ")
    }

    /// The `filter` block's `mz` value (an open upper bound is `null`).
    pub fn to_json(&self) -> serde_json::Value {
        let pair = |(a, b): (f64, f64)| serde_json::json!([a, if b.is_finite() { serde_json::json!(b) } else { serde_json::Value::Null }]);
        serde_json::json!({
            "all_levels": self.all.map(pair),
            "levels": self.levels.iter().map(|(l, r)| (l.to_string(), pair(*r))).collect::<serde_json::Map<_, _>>(),
        })
    }
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// The plan: which points stay, read through the reader
// ══════════════════════════════════════════════════════════════════════════════════════════════

/// TIC, base peak `(m/z, intensity, position)` and lowest / highest m/z `(value, position)` over a
/// spectrum's kept points, as the reader returns them.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub tic: f64,
    pub base: Option<(f64, f64, u64)>,
    pub lo: Option<(f64, u64)>,
    pub hi: Option<(f64, u64)>,
}

/// One spectrum of one signal facet: its points before and after, the kept positions.
#[derive(Debug, Clone, Default)]
pub struct SpectrumPlan {
    pub orig: u64,
    pub kept: u64,
    /// The kept points as `[start, end)` positions in stored order.
    pub ranges: Vec<(u64, u64)>,
    pub summary: Summary,
    /// Point layout, a spectrum the cut changes: the m/z the reader returns per stored point (what a
    /// kept zero-run marker gets written as).
    pub values: Option<Vec<f64>>,
    /// The spectrum's delta model (`spectra_data` only): how the reader fills a null marker.
    pub model: Option<RegressionDeltaModel<f64>>,
}

impl SpectrumPlan {
    pub fn touched(&self) -> bool {
        self.kept != self.orig
    }

    fn keeps(&self, pos: u64) -> bool {
        let at = self.ranges.partition_point(|&(_, end)| end <= pos);
        self.ranges.get(at).is_some_and(|&(start, _)| start <= pos)
    }
}

/// What `--mz` does to one signal facet, per spectrum (by the source's index), for the spectra the
/// run keeps and that have a range.
#[derive(Debug, Default)]
pub struct FacetPlan {
    pub spectra: HashMap<u64, SpectrumPlan>,
    /// Numpress chunks the cut compressed under another fixed point, and the largest change of a
    /// kept m/z that made (within the source chunk's bound; every other kept m/z is bit for bit).
    pub numpress_reencoded: u64,
    pub numpress_max_error: f64,
}

impl FacetPlan {
    pub fn points_removed(&self) -> u64 {
        self.spectra.values().map(|s| s.orig - s.kept).sum()
    }

    pub fn spectra_changed(&self) -> usize {
        self.spectra.values().filter(|s| s.touched()).count()
    }

    pub fn any(&self) -> bool {
        self.spectra.values().any(SpectrumPlan::touched)
    }

    fn get(&self, i: u64) -> Option<&SpectrumPlan> {
        self.spectra.get(&i).filter(|s| s.orig > 0)
    }

    /// A numpress chunk compressed under another fixed point moved these kept m/z: the summaries
    /// follow the values written.
    fn apply_replacements(&mut self, replaced: &[(u64, u64, f64)]) {
        for &(spectrum, pos, value) in replaced {
            let Some(s) = self.spectra.get_mut(&spectrum) else { continue };
            if let Some(b) = s.summary.base.as_mut().filter(|b| b.2 == pos) {
                b.0 = value;
            }
            for e in [s.summary.lo.as_mut(), s.summary.hi.as_mut()].into_iter().flatten() {
                if e.1 == pos {
                    e.0 = value;
                }
            }
        }
    }
}

/// One signal facet for [`plan`]: the spectra with rows in it, and whether it is in the point layout.
pub struct FacetInput {
    pub present: BTreeSet<u64>,
    pub point: bool,
}

/// Read every spectrum `keep` admits that has a range, in the facets given (`data` = `spectra_data`,
/// `peaks` = `spectra_peaks`), through the reader, and decide its kept points.
pub fn plan(
    input: &Path,
    ranges: &MzRanges,
    levels: &HashMap<u64, u8>,
    keep: &dyn Fn(u64) -> bool,
    data: Option<&FacetInput>,
    peaks: Option<&FacetInput>,
) -> Result<(Option<FacetPlan>, Option<FacetPlan>)> {
    let mut reader = mzpeak_prototyping::MzPeakReader::new(input).with_context(|| format!("opening {} to read its spectra", input.display()))?;
    let mut out = [None, None];
    for (slot, (facet, is_peaks)) in [(data, false), (peaks, true)].into_iter().enumerate() {
        let Some(facet) = facet else { continue };
        let mut fp = FacetPlan::default();
        for &i in &facet.present {
            if !keep(i) {
                continue;
            }
            let Some((lo, hi)) = ranges.range_for(levels.get(&i).copied()) else { continue };
            let arrays = if is_peaks { reader.get_spectrum_peak_arrays_for(i) } else { reader.get_spectrum_arrays(i) }
                .with_context(|| format!("reading spectrum {i}"))?;
            let Some(arrays) = arrays else { continue };
            let Some(mz) = arrays.get(&ArrayType::MZArray) else {
                bail!("spectrum {i}: the reader returns no m/z array, so --mz has nothing to cut by");
            };
            let mz = mz.to_f64().with_context(|| format!("spectrum {i}: m/z"))?.to_vec();
            let intensity = match arrays.get(&ArrayType::IntensityArray) {
                Some(a) => a.to_f64().with_context(|| format!("spectrum {i}: intensity"))?.to_vec(),
                None => vec![0.0; mz.len()],
            };
            let mut sp = SpectrumPlan { orig: mz.len() as u64, ..Default::default() };
            for (p, (&m, &int)) in mz.iter().zip(&intensity).enumerate() {
                if !(m >= lo && m <= hi) {
                    continue;
                }
                let p = p as u64;
                sp.kept += 1;
                match sp.ranges.last_mut() {
                    Some(last) if last.1 == p => last.1 = p + 1,
                    _ => sp.ranges.push((p, p + 1)),
                }
                let s = &mut sp.summary;
                s.tic += int;
                if s.base.is_none_or(|(_, b, _)| int > b) {
                    s.base = Some((m, int, p));
                }
                if s.lo.is_none_or(|(v, _)| m < v) {
                    s.lo = Some((m, p));
                }
                if s.hi.is_none_or(|(v, _)| m > v) {
                    s.hi = Some((m, p));
                }
            }
            if sp.touched() {
                if facet.point {
                    sp.values = Some(mz);
                }
                if !is_peaks {
                    sp.model = reader.metadata.model_deltas_for(i as usize);
                }
            }
            fp.spectra.insert(i, sp);
        }
        out[slot] = Some(fp);
    }
    let [d, p] = out;
    Ok((d, p))
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// The cut
// ══════════════════════════════════════════════════════════════════════════════════════════════

/// The role of a signal column, from the facet's array index (the spec's way to resolve them), else
/// from its field metadata or conventional name.
#[derive(Debug, Clone, PartialEq)]
enum Role {
    Index,
    Start,
    End,
    Encoding,
    /// The main axis values (`chunk_values` / the point layout's m/z).
    Main,
    /// A transform column of the main axis: numpress bytes or a grid struct.
    MainTransform,
    /// A per-point array beside the main axis (a list, or a grid struct).
    Secondary,
    /// A per-point array stored through a numpress byte transform.
    SecondaryBytes(ByteCodec),
    /// A per-row value (not a list): copied with its row.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ByteCodec {
    Slof,
    Pic,
}

/// Cuts one signal facet's batches to a [`FacetPlan`] ([`Cutter::cut`]).
pub struct Cutter<'a> {
    plan: &'a FacetPlan,
    field: String,
    chunked: bool,
    /// The main axis is 32-bit (the reader returns it as f32).
    main_f32: bool,
    roles: Vec<(String, Role)>,
    /// The intensity columns (MS:1000515): a kept zero-run marker's null intensity is written as the 0
    /// the reader returns for it.
    intensity: Vec<String>,
    state: RefCell<CutState>,
}

#[derive(Default)]
struct CutState {
    /// Points seen so far per spectrum the plan changes (its position counter).
    seen: HashMap<u64, u64>,
    /// `(spectrum, position, new m/z)` of a numpress fallback.
    replaced: Vec<(u64, u64, f64)>,
    numpress_reencoded: u64,
    numpress_max_error: f64,
}

fn axis_index(footer: &ParquetMetaData, key: &str) -> Result<Option<serde_json::Value>> {
    footer.file_metadata().key_value_metadata().into_iter().flatten()
        .find(|kv| kv.key == key).and_then(|kv| kv.value.as_deref())
        .map(|json| serde_json::from_str(json).with_context(|| format!("reading {key}")))
        .transpose()
}

/// What a cut facet reports back ([`Cutter::finish`]).
pub struct CutOutcome {
    pub replaced: Vec<(u64, u64, f64)>,
    pub numpress_reencoded: u64,
    pub numpress_max_error: f64,
}

impl<'a> Cutter<'a> {
    /// For the spectrum signal facet whose struct column is `field` (`point` or `chunk`).
    pub fn new(footer: &ParquetMetaData, schema: &arrow::datatypes::Schema, field: &str, plan: &'a FacetPlan, member: &str) -> Result<Self> {
        let index = axis_index(footer, mzpeak_prototyping::constants::SPECTRUM_ARRAY_INDEX)?;
        let entries: Vec<serde_json::Value> = index.as_ref().and_then(|i| i["entries"].as_array().cloned()).unwrap_or_default();
        let entry_of = |child: &str| entries.iter().find(|e| e["path"].as_str() == Some(&format!("{field}.{child}"))).cloned();
        let (_, root) = schema.column_with_name(field).ok_or_else(|| anyhow!("{member}: no `{field}` struct"))?;
        let DataType::Struct(children) = root.data_type() else { bail!("{member}: `{field}` is not a struct") };
        let chunked = field == "chunk" || children.iter().any(|c| c.name().ends_with("chunk_values"));
        let mut roles = Vec::new();
        let mut intensity = Vec::new();
        let mut main_f32 = false;
        for (i, child) in children.iter().enumerate() {
            let name = child.name().as_str();
            let meta = |k: &str| child.metadata().get(k).cloned();
            let entry = entry_of(name);
            let get = |k: &str, fallback: &str| -> String {
                entry.as_ref().and_then(|e| e[k].as_str().map(str::to_string)).or_else(|| meta(fallback)).unwrap_or_default()
            };
            let (format, array, transform, dtype) = (get("buffer_format", "buffer_format"), get("array_type", "array_accession"), get("transform", "transform"), get("data_type", "data_type_accession"));
            let (format, array) = (format.as_str(), array.as_str());
            let is_list = matches!(child.data_type(), DataType::List(_) | DataType::LargeList(_));
            if array == "MS:1000515" || array.is_empty() && name == "intensity" {
                intensity.push(name.to_string());
            }
            let role = if i == 0 || format == "index" {
                Role::Index
            } else if format == "chunk_start" || (format.is_empty() && name.ends_with("chunk_start")) {
                Role::Start
            } else if format == "chunk_end" || (format.is_empty() && name.ends_with("chunk_end")) {
                Role::End
            } else if format == "chunk_encoding" || (format.is_empty() && name == "chunk_encoding") {
                Role::Encoding
            } else if chunked && (format == "chunk_values" || (format.is_empty() && name.ends_with("chunk_values"))) {
                if format == "chunk_values" && array != MZ_ARRAY {
                    bail!(
                        "{member}: the chunk main axis is {array}, not an m/z array (MS:1000514): --mz cuts m/z \
                         only (an integer TOF axis is not supported; convert the run with an m/z axis)"
                    );
                }
                main_f32 = dtype == "MS:1000521";
                Role::Main
            } else if chunked && (format == "chunk_transform" && array == MZ_ARRAY
                || format.is_empty() && name.starts_with("mz") && (name.contains("numpress") || name.ends_with("_grid")))
            {
                Role::MainTransform
            } else if !chunked && (array == MZ_ARRAY && matches!(format, "point" | "") || format.is_empty() && name == "mz") {
                Role::Main
            } else if is_list && (transform.contains("1002314") || name.contains("slof")) {
                Role::SecondaryBytes(ByteCodec::Slof)
            } else if is_list && (transform.contains("1002313") || name.contains("numpress_pic")) {
                Role::SecondaryBytes(ByteCodec::Pic)
            } else if chunked && format == "chunk_transform" && is_list {
                bail!("{member}: `{name}` stores the {array} array through a byte transform {transform} --mz cannot cut");
            } else if is_list || matches!(child.data_type(), DataType::Struct(_)) || !chunked {
                Role::Secondary
            } else {
                Role::Other
            };
            roles.push((name.to_string(), role));
        }
        if !roles.iter().any(|(_, r)| *r == Role::Main) {
            bail!("{member}: no m/z array found in `{field}`; --mz needs the spectra's m/z (MS:1000514)");
        }
        if chunked && ![Role::Start, Role::End, Role::Encoding].iter().all(|r| roles.iter().any(|(_, x)| x == r)) {
            bail!("{member}: the chunk layout lacks its chunk_start / chunk_end / chunk_encoding columns");
        }
        Ok(Self { plan, field: field.to_string(), chunked, main_f32, roles, intensity, state: RefCell::new(CutState::default()) })
    }

    /// Start again (the re-encode retries a facet from its first batch).
    pub fn reset(&self) {
        *self.state.borrow_mut() = CutState::default();
    }

    /// What the cut did, after checking that it saw every point the plan counted.
    pub fn finish(self) -> Result<CutOutcome> {
        let state = self.state.into_inner();
        for (i, s) in &self.plan.spectra {
            if s.touched() {
                let seen = state.seen.get(i).copied().unwrap_or(0);
                if seen != s.orig {
                    bail!("spectrum {i}: the facet stores {seen} points where the reader returned {}; --mz stops rather than cut the wrong ones", s.orig);
                }
            }
        }
        Ok(CutOutcome { replaced: state.replaced, numpress_reencoded: state.numpress_reencoded, numpress_max_error: state.numpress_max_error })
    }

    fn touched(&self, spectrum: u64) -> Option<&'a SpectrumPlan> {
        self.plan.spectra.get(&spectrum).filter(|s| s.touched())
    }

    fn col(&self, s: &StructArray, role: &Role) -> Option<(String, ArrayRef)> {
        self.roles.iter().find(|(_, r)| r == role).map(|(n, _)| (n.clone(), s.column_by_name(n).unwrap().clone()))
    }

    /// Cut one batch (keyed by the source's spectrum indices: before any renumbering).
    pub fn cut(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        let pos = batch.schema().index_of(&self.field)?;
        let s = batch.column(pos).as_struct().clone();
        let out = if self.chunked { self.cut_chunks(&s)? } else { self.cut_points(&s)? };
        let rows = out.len();
        if rows == batch.num_rows() && out.columns().iter().zip(s.columns()).all(|(a, b)| Arc::ptr_eq(a, b)) {
            return Ok(batch.clone());
        }
        if batch.num_columns() != 1 {
            bail!("a signal facet with columns beside `{}` cannot be cut by --mz", self.field);
        }
        let opts = arrow::array::RecordBatchOptions::new().with_row_count(Some(rows));
        Ok(RecordBatch::try_new_with_options(batch.schema(), vec![Arc::new(out)], &opts)?)
    }

    fn cut_points(&self, s: &StructArray) -> Result<StructArray> {
        let index = to_u64(s.column(0)).ok_or_else(|| anyhow!("the spectrum index is not an integer column"))?;
        let mut keep = vec![true; s.len()];
        // A kept zero-run marker of a spectrum the cut changes: (row, the m/z the reader gave it).
        let mut fill: Vec<(usize, f64)> = Vec::new();
        let (main_name, main) = self.col(s, &Role::Main).unwrap();
        let mut state = self.state.borrow_mut();
        for (r, k) in keep.iter_mut().enumerate() {
            let spectrum = index.value(r);
            let Some(plan) = self.touched(spectrum) else { continue };
            let at = state.seen.entry(spectrum).or_default();
            let pos = *at;
            *at += 1;
            *k = plan.keeps(pos);
            if *k && main.is_null(r) && plan.model.is_some() {
                let v = plan.values.as_ref().and_then(|v| v.get(pos as usize)).copied()
                    .ok_or_else(|| anyhow!("spectrum {spectrum}: no reconstructed m/z for point {pos}"))?;
                fill.push((r, v));
            }
        }
        drop(state);
        if keep.iter().all(|k| *k) && fill.is_empty() {
            return Ok(s.clone());
        }
        let mut s = s.clone();
        if !fill.is_empty() {
            // Written as the reader reconstructed it: after the cut its neighbours differ.
            let base = arrow::compute::cast(&main, &DataType::Float64)?;
            let base = base.as_primitive::<Float64Type>();
            let mut values: Vec<Option<f64>> = base.iter().collect();
            for &(r, v) in &fill {
                values[r] = Some(v);
            }
            let new: ArrayRef = Arc::new(Float64Array::from(values));
            let new = arrow::compute::cast(&new, main.data_type())?;
            let p = s.fields().iter().position(|f| f.name() == &main_name).unwrap();
            let DataType::Struct(fields) = s.data_type() else { unreachable!() };
            let mut children = s.columns().to_vec();
            children[p] = new;
            // Its intensity, null beside a marker, as the 0 the reader returns for it: a spectrum
            // whose kept points are all markers would otherwise lose its intensity array.
            for name in &self.intensity {
                let Some(q) = s.fields().iter().position(|f| f.name() == name) else { continue };
                let col = &children[q];
                if col.data_type().is_numeric() && fill.iter().any(|(r, _)| col.is_null(*r)) {
                    let base = arrow::compute::cast(col, &DataType::Float64)?;
                    let mut values: Vec<Option<f64>> = base.as_primitive::<Float64Type>().iter().collect();
                    for (r, _) in &fill {
                        values[*r].get_or_insert(0.0);
                    }
                    let new: ArrayRef = Arc::new(Float64Array::from(values));
                    children[q] = arrow::compute::cast(&new, col.data_type())?;
                }
            }
            let fields = fields.clone();
            // A nullable main column stays the column it was.
            s = StructArray::try_new(fields, children, s.nulls().cloned())?;
        }
        let filtered = filter_record_batch(&RecordBatch::from(s), &BooleanArray::from(keep))?;
        Ok(StructArray::from(filtered))
    }

    fn cut_chunks(&self, s: &StructArray) -> Result<StructArray> {
        let n_rows = s.len();
        let index = to_u64(s.column(0)).ok_or_else(|| anyhow!("the spectrum index is not an integer column"))?;
        let (_, start) = self.col(s, &Role::Start).unwrap();
        let (_, end) = self.col(s, &Role::End).unwrap();
        let starts = arrow::compute::cast(&start, &DataType::Float64)?;
        let starts = starts.as_primitive::<Float64Type>().clone();
        let ends = arrow::compute::cast(&end, &DataType::Float64)?;
        let ends = ends.as_primitive::<Float64Type>().clone();
        let (_, encoding) = self.col(s, &Role::Encoding).unwrap();
        let encodings = AnyCURIEArray::try_from(&encoding).map_err(|_| anyhow!("chunk_encoding is not a CURIE column"))?.to_vec();
        let (main_name, main) = self.col(s, &Role::Main).unwrap();
        let transforms: Vec<ArrayRef> = self.roles.iter().filter(|(_, r)| *r == Role::MainTransform).map(|(n, _)| s.column_by_name(n).unwrap().clone()).collect();
        let numpress = transforms.iter().find(|c| matches!(c.data_type(), DataType::LargeList(f) | DataType::List(f) if f.data_type() == &DataType::UInt8));
        let grid = transforms.iter().find(|c| matches!(c.data_type(), DataType::Struct(_)));

        let mut plans: Vec<RowPlan> = Vec::with_capacity(n_rows);
        let mut state = self.state.borrow_mut();
        for row in 0..n_rows {
            let spectrum = index.value(row);
            let Some(plan) = self.touched(spectrum) else {
                plans.push(RowPlan::keep(row));
                continue;
            };
            // An absent chunk (null bounds) carries no point.
            let (Some(start_v), Some(end_v)) = (starts.is_valid(row).then(|| starts.value(row)), ends.is_valid(row).then(|| ends.value(row))) else {
                plans.push(RowPlan::keep(row));
                continue;
            };
            let decoded = decode_row(&main, numpress, grid, encodings[row], row, start_v, end_v, plan.model.as_ref(), self.main_f32)
                .with_context(|| format!("decoding the m/z chunk of spectrum {spectrum} (row {row}, {main_name})"))?;
            let n = decoded.mz.len();
            let at = state.seen.entry(spectrum).or_default();
            let first = *at;
            *at += n as u64;
            let sel: Vec<usize> = (0..n).filter(|&p| plan.keeps(first + p as u64)).collect();
            if sel.is_empty() {
                plans.push(RowPlan { row, kind: PlanKind::Drop });
                continue;
            }
            if sel.len() == n {
                plans.push(RowPlan::keep(row));
                continue;
            }
            let new = reencode_row(&decoded, &main, row, &sel)
                .with_context(|| format!("re-encoding the m/z chunk of spectrum {spectrum} (row {row})"))?;
            if let Some(changed) = &new.changed {
                state.numpress_reencoded += 1;
                for &(k, value, error) in changed {
                    state.replaced.push((spectrum, first + sel[k] as u64, value));
                    state.numpress_max_error = state.numpress_max_error.max(error);
                }
            }
            plans.push(RowPlan { row, kind: PlanKind::Cut { sel, n, new } });
        }
        drop(state);
        if plans.iter().all(|p| matches!(p.kind, PlanKind::Keep)) {
            return Ok(s.clone());
        }
        build_struct(s, &plans, &self.roles)
    }
}

/// One output row: the source row and what happens to it.
struct RowPlan {
    row: usize,
    kind: PlanKind,
}

impl RowPlan {
    fn keep(row: usize) -> Self {
        Self { row, kind: PlanKind::Keep }
    }
}

enum PlanKind {
    Keep,
    Drop,
    /// Keep the points `sel` of the row's `n`; `new` holds the re-encoded main axis.
    Cut { sel: Vec<usize>, n: usize, new: NewMain },
}

/// The re-encoded main axis of a cut row.
struct NewMain {
    start: f64,
    end: f64,
    /// Replacement `chunk_values` list content, or `None` to take `take` positions from the source.
    values: Option<ArrayRef>,
    take: Option<Vec<usize>>,
    numpress: Option<Vec<u8>>,
    grid_indices: Option<Vec<u32>>,
    /// A numpress chunk compressed under another fixed point: `(kept point, new m/z, change)` of
    /// every kept point whose value moved.
    changed: Option<Vec<(usize, f64, f64)>>,
}

struct Decoded {
    /// One per point, as the reader decodes it (a null marker filled in from the delta model, or
    /// the stored slot's value without one).
    mz: Vec<f64>,
    kind: Enc,
    /// Basic / delta: the stored values hold null markers.
    has_nulls: bool,
}

enum Enc {
    Basic,
    Delta,
    /// `raw`: the codec's f64 values (a zero marker filled in), what a re-encode must give back; the
    /// reader rounds them to f32 for a 32-bit axis (`Decoded::mz`).
    Numpress { fixed_point: f64, raw: Vec<f64>, f32_axis: bool },
    Grid { indices: Vec<u32> },
}

fn list_offsets(col: &ArrayRef) -> Option<Vec<i64>> {
    match col.data_type() {
        DataType::LargeList(_) => Some(col.as_list::<i64>().value_offsets().to_vec()),
        DataType::List(_) => Some(col.as_list::<i32>().value_offsets().iter().map(|&o| o as i64).collect()),
        _ => None,
    }
}

fn list_row(col: &ArrayRef, row: usize) -> Option<ArrayRef> {
    if col.is_null(row) {
        return None;
    }
    match col.data_type() {
        DataType::LargeList(_) => Some(col.as_list::<i64>().value(row)),
        DataType::List(_) => Some(col.as_list::<i32>().value(row)),
        _ => None,
    }
}

/// Decode one chunk row's main axis to one m/z per point, the way the reader's chunk decoder does
/// (`ChunkingStrategy::decode_arrow`, `decode_main_grid`).
#[allow(clippy::too_many_arguments)]
fn decode_row(
    main: &ArrayRef,
    numpress: Option<&ArrayRef>,
    grid: Option<&ArrayRef>,
    enc: mzdata::params::CURIE,
    row: usize,
    start: f64,
    end: f64,
    model: Option<&RegressionDeltaModel<f64>>,
    f32_axis: bool,
) -> Result<Decoded> {
    let as_axis = |v: f64| if f32_axis { v as f32 as f64 } else { v };
    match enc {
        e if e == NO_COMPRESSION || e == DELTA_ENCODE => {
            let values = list_row(main, row).unwrap_or_else(|| arrow::array::new_empty_array(&DataType::Float64));
            let has_nulls = values.null_count() > 0;
            let delta = e == DELTA_ENCODE;
            let mz = match values.data_type() {
                DataType::Float64 => decode_values::<Float64Type>(values.as_primitive(), start, delta, model),
                DataType::Float32 => decode_values::<Float32Type>(values.as_primitive(), start, delta, model),
                t => bail!("chunk values of type {t} are not supported"),
            };
            Ok(Decoded { mz, kind: if delta { Enc::Delta } else { Enc::Basic }, has_nulls })
        }
        e if e == NUMPRESS_LINEAR => {
            let bytes = numpress.and_then(|c| list_row(c, row)).ok_or_else(|| anyhow!("a numpress row without its bytes"))?;
            let bytes = bytes.as_primitive::<arrow::datatypes::UInt8Type>().values().to_vec();
            if bytes.len() < 8 {
                bail!("a numpress chunk of {} bytes", bytes.len());
            }
            let fixed_point = f64::from_be_bytes(bytes[..8].try_into().unwrap());
            let raw = numpress_rs::numpress_decompress(&bytes).map_err(|e| anyhow!("numpress: {e:?}"))?;
            // An older writer's zero markers, filled in from the model as the reader does.
            let filled = match model {
                Some(model) if raw.iter().skip(1).take(raw.len().saturating_sub(2)).any(|v| *v == 0.0) => {
                    let marked: Float64Array = raw.iter().enumerate().map(|(i, &v)| (v != 0.0 || i == 0 || i + 1 == raw.len()).then_some(v)).collect();
                    mzpeak_prototyping::filter::fill_nulls_for(&marked, model)
                }
                _ => raw,
            };
            let _ = end;
            Ok(Decoded { mz: filled.iter().copied().map(as_axis).collect(), kind: Enc::Numpress { fixed_point, raw: filled, f32_axis }, has_nulls: false })
        }
        e if e == GRID_ENCODING => {
            let grid = grid.ok_or_else(|| anyhow!("a grid row without its grid column"))?.as_struct();
            if grid.is_null(row) {
                bail!("a grid row whose grid struct is null");
            }
            let grid_type = grid.column_by_name("grid_type").ok_or_else(|| anyhow!("grid without grid_type"))?;
            let grid_type = arrow::compute::cast(grid_type, &DataType::LargeUtf8)?;
            let grid_type = mzpeak_prototyping::param::parse_curie(grid_type.as_string::<i64>().value(row)).map_err(|e| anyhow!(e))?;
            let params = list_row(grid.column_by_name("parameters").ok_or_else(|| anyhow!("grid without parameters"))?, row)
                .ok_or_else(|| anyhow!("grid row without parameters"))?;
            let params = arrow::compute::cast(&params, &DataType::Float64)?;
            let model = GridEncoding::from_parameters(grid_type, params.as_primitive::<Float64Type>().values())
                .ok_or_else(|| anyhow!("unknown grid model {grid_type}"))?;
            let deltas = list_row(grid.column_by_name("indices").ok_or_else(|| anyhow!("grid without indices"))?, row)
                .ok_or_else(|| anyhow!("grid row without indices"))?;
            let deltas = arrow::compute::cast(&deltas, &DataType::UInt32)?;
            let mut indices = Vec::with_capacity(deltas.len());
            let mut at = 0u32;
            for d in deltas.as_primitive::<arrow::datatypes::UInt32Type>().values() {
                at = at.checked_add(*d).ok_or_else(|| anyhow!("grid indices overflow"))?;
                indices.push(at);
            }
            let (Some(&first), Some(&last)) = (indices.first(), indices.last()) else { bail!("an empty grid row") };
            if !mzpeak_prototyping::grid::grid_bound_agrees(model.from_index(first), start)
                || !mzpeak_prototyping::grid::grid_bound_agrees(model.from_index(last), end)
            {
                bail!(
                    "the grid row's model decodes its end points to {}..{}, not its stored bounds {start}..{end}: a \
                     legacy grid (the historical square-root scale); rewrite the archive once without --mz, then \
                     filter the result",
                    model.from_index(first), model.from_index(last)
                );
            }
            let mz = indices.iter().map(|&i| as_axis(model.from_index(i))).collect();
            Ok(Decoded { mz, kind: Enc::Grid { indices }, has_nulls: false })
        }
        other => bail!("chunk encoding {other} is not supported by --mz"),
    }
}

/// Basic: the start point, then the stored values. Delta: the start, then the running sum in the
/// stored type. Null markers are filled from `model` as the reader fills them (`fill_nulls_for`);
/// without one the reader returns the null slots' stored values, and so does this.
fn decode_values<T>(values: &PrimitiveArray<T>, start: f64, delta: bool, model: Option<&RegressionDeltaModel<f64>>) -> Vec<f64>
where
    T: arrow::datatypes::ArrowPrimitiveType,
    T::Native: num_traits::Float + Into<f64> + std::ops::AddAssign,
    PrimitiveArray<T>: From<Vec<Option<T::Native>>>,
{
    let start_n: T::Native = num_traits::NumCast::from(start).unwrap();
    if values.null_count() == 0 {
        let mut out = Vec::with_capacity(values.len() + 1);
        let mut state = start_n;
        out.push(state.into());
        for v in values.values().iter() {
            if delta {
                state += *v;
                out.push(state.into());
            } else {
                out.push((*v).into());
            }
        }
        return out;
    }
    if delta {
        let decoded = mzpeak_prototyping::filter::null_delta_decode(values, start_n);
        match model {
            Some(model) => mzpeak_prototyping::filter::fill_nulls_for(&decoded, model).into_iter().map(Into::into).collect(),
            None => decoded.values().iter().map(|v| (*v).into()).collect(),
        }
    } else {
        let mut out = vec![start_n.into()];
        match model {
            Some(model) => out.extend(mzpeak_prototyping::filter::fill_nulls_for(values, model).into_iter().map(Into::into)),
            None => out.extend(values.values().iter().map(|v| (*v).into())),
        }
        out
    }
}

/// Encode the points `sel` of a decoded row again, as the row's own encoding.
fn reencode_row(d: &Decoded, main: &ArrayRef, row: usize, sel: &[usize]) -> Result<NewMain> {
    let kept: Vec<f64> = sel.iter().map(|&p| d.mz[p]).collect();
    let blank = NewMain { start: kept[0], end: kept[kept.len() - 1], values: None, take: None, numpress: None, grid_indices: None, changed: None };
    let contiguous = sel.windows(2).all(|w| w[1] == w[0] + 1);
    match &d.kind {
        // The stored values of points first+1..=last are values first..last: taken as they are.
        Enc::Basic | Enc::Delta if contiguous && !d.has_nulls => Ok(NewMain { take: Some((sel[0]..sel[sel.len() - 1]).collect()), ..blank }),
        Enc::Basic | Enc::Delta => {
            // The kept values as the reader returns them, encoded by the writer's encoder, no marker.
            let values = list_row(main, row).unwrap_or_else(|| arrow::array::new_empty_array(&DataType::Float64));
            let delta = matches!(d.kind, Enc::Delta);
            let strategy = if delta { ChunkingStrategy::Delta { chunk_size: 0.0 } } else { ChunkingStrategy::Basic { chunk_size: 0.0 } };
            let (start, end, stored) = match values.data_type() {
                DataType::Float32 => {
                    let arr: PrimitiveArray<Float32Type> = kept.iter().map(|v| Some(*v as f32)).collect();
                    strategy.encode_arrow(&arr)
                }
                _ => {
                    let arr: PrimitiveArray<Float64Type> = kept.iter().map(|v| Some(*v)).collect();
                    strategy.encode_arrow(&arr)
                }
            };
            let again: Vec<f64> = match stored.data_type() {
                DataType::Float32 => decode_values::<Float32Type>(stored.as_primitive(), start, delta, None),
                _ => decode_values::<Float64Type>(stored.as_primitive(), start, delta, None),
            };
            if again.len() != kept.len() || again.iter().zip(&kept).any(|(a, b)| a.to_bits() != b.to_bits()) {
                bail!("the re-encoded chunk does not decode to its kept m/z");
            }
            Ok(NewMain { start, end, values: Some(stored), ..blank })
        }
        Enc::Numpress { fixed_point, raw, f32_axis } => {
            let as_axis = |v: f64| if *f32_axis { v as f32 as f64 } else { v };
            let kept: Vec<f64> = sel.iter().map(|&p| raw[p]).collect();
            let blank = NewMain { start: as_axis(kept[0]), end: as_axis(kept[kept.len() - 1]), ..blank };
            let compress = |fp: f64| -> Option<(Vec<u8>, Vec<f64>)> {
                let bytes = numpress_rs::numpress_compress(&kept, fp).ok()?;
                let again = numpress_rs::numpress_decompress(&bytes).ok()?;
                (again.len() == kept.len()).then_some((bytes, again))
            };
            // The chunk's own fixed point: each kept value is an integer over it, so it encodes to
            // the same integer and decodes to the same value.
            if let Some((bytes, again)) = compress(*fixed_point) {
                if again.iter().zip(&kept).all(|(a, b)| a.to_bits() == b.to_bits()) {
                    return Ok(NewMain { numpress: Some(bytes), ..blank });
                }
            }
            // That fixed point cannot encode the kept run (its first values overflow the codec's
            // integers, or an older writer's zero marker was filled in): the codec's own choice, or
            // the source's again, accepted only within the SOURCE chunk's bound.
            let largest = kept.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            let bound = crate::fidelity::numpress_bound(*fixed_point, largest);
            let optimal = numpress_rs::optimal_scaling(&kept);
            let mut best: Option<(Vec<u8>, Vec<f64>, f64)> = None;
            for fp in [*fixed_point, optimal] {
                if !(fp.is_finite() && fp > 0.0) {
                    continue;
                }
                let Some((bytes, again)) = compress(fp) else { continue };
                let error = again.iter().zip(&kept).fold(0.0f64, |m, (a, b)| m.max((a - b).abs()));
                if error <= bound && best.as_ref().is_none_or(|b| error < b.2) {
                    best = Some((bytes, again, error));
                }
            }
            let Some((bytes, again, _)) = best else {
                bail!(
                    "the numpress chunk cannot be compressed again within its own error bound ({bound:e} m/z at fixed \
                     point {fixed_point}); --mz stops rather than store coarser m/z"
                );
            };
            let changed = again.iter().zip(&kept).enumerate().filter(|(_, (a, b))| as_axis(**a).to_bits() != as_axis(**b).to_bits())
                .map(|(k, (a, b))| (k, as_axis(*a), (a - b).abs())).collect();
            Ok(NewMain { start: as_axis(again[0]), end: as_axis(again[again.len() - 1]), numpress: Some(bytes), changed: Some(changed), ..blank })
        }
        Enc::Grid { indices } => {
            let kept: Vec<u32> = sel.iter().map(|&p| indices[p]).collect();
            if kept.windows(2).any(|w| w[1] < w[0]) {
                bail!("a grid row's indices are not ascending");
            }
            let mut deltas = Vec::with_capacity(kept.len());
            deltas.push(kept[0]);
            deltas.extend(kept.windows(2).map(|w| w[1] - w[0]));
            Ok(NewMain { grid_indices: Some(deltas), ..blank })
        }
    }
}

/// What a list column's output row holds.
enum Fill {
    /// The source row as it is.
    Keep,
    /// These positions of the source row, which must hold `n` values when `n` is given.
    Take(Vec<usize>, Option<usize>),
    /// New content.
    New(ArrayRef),
}

/// Rebuild a list column for the output rows: `fill(i)` says what output row `i` (source row
/// `rows[i]`) holds. The list's field, offset width and row nulls are kept.
fn rebuild_list(col: &ArrayRef, rows: &[usize], fill: &dyn Fn(usize) -> Result<Fill>) -> Result<ArrayRef> {
    match col.data_type() {
        DataType::LargeList(_) => rebuild_list_of::<i64>(col.as_list::<i64>(), rows, fill),
        DataType::List(_) => rebuild_list_of::<i32>(col.as_list::<i32>(), rows, fill),
        t => bail!("expected a list column, found {t}"),
    }
}

fn rebuild_list_of<O: OffsetSizeTrait>(list: &GenericListArray<O>, rows: &[usize], fill: &dyn Fn(usize) -> Result<Fill>) -> Result<ArrayRef> {
    let values = list.values().clone();
    let offsets = list.value_offsets();
    let mut parts: Vec<ArrayRef> = vec![values.clone()];
    let mut appended = values.len();
    let mut take: Vec<u64> = Vec::new();
    let mut out_offsets: Vec<O> = vec![O::zero()];
    let mut nulls: Vec<bool> = Vec::with_capacity(rows.len());
    for (i, &r) in rows.iter().enumerate() {
        let valid = list.is_valid(r);
        nulls.push(valid);
        if valid {
            let (a, b) = (offsets[r].as_usize(), offsets[r + 1].as_usize());
            match fill(i)? {
                Fill::Keep => take.extend((a..b).map(|v| v as u64)),
                Fill::Take(pos, n) => {
                    if n.is_some_and(|n| n != b - a) || pos.iter().any(|&p| p >= b - a) {
                        bail!("a per-point column holds {} values where its chunk has {} points", b - a, n.unwrap_or(0));
                    }
                    take.extend(pos.iter().map(|&p| (a + p) as u64));
                }
                Fill::New(arr) => {
                    let arr = if arr.data_type() == values.data_type() {
                        arr
                    } else {
                        let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
                        arrow::compute::cast_with_options(&arr, values.data_type(), &opts).context("a re-encoded value does not fit the column's type")?
                    };
                    take.extend((appended..appended + arr.len()).map(|v| v as u64));
                    appended += arr.len();
                    parts.push(arr);
                }
            }
        }
        out_offsets.push(O::usize_as(take.len()));
    }
    let source = if parts.len() == 1 {
        values
    } else {
        let refs: Vec<&dyn Array> = parts.iter().map(|a| a.as_ref()).collect();
        arrow::compute::concat(&refs)?
    };
    let new_values = arrow::compute::take(&source, &UInt64Array::from(take), None)?;
    let (DataType::LargeList(field) | DataType::List(field)) = list.data_type() else { unreachable!() };
    let nulls = list.nulls().map(|_| NullBuffer::from(nulls));
    Ok(Arc::new(GenericListArray::<O>::try_new(field.clone(), OffsetBuffer::new(out_offsets.into()), new_values, nulls)?))
}

/// Rebuild a grid struct column (`grid_type`, `parameters`, `indices`): `indices` by `fill`, the rest
/// with their rows.
fn rebuild_grid(col: &ArrayRef, rows: &[usize], fill: &dyn Fn(usize) -> Result<Fill>) -> Result<ArrayRef> {
    let s = col.as_struct();
    let DataType::Struct(fields) = s.data_type() else { unreachable!() };
    let take_rows = UInt64Array::from(rows.iter().map(|&r| r as u64).collect::<Vec<_>>());
    let mut children = Vec::with_capacity(fields.len());
    for (f, child) in fields.iter().zip(s.columns()) {
        let new = if f.name() == "indices" {
            rebuild_list(child, rows, fill)?
        } else if matches!(child.data_type(), DataType::List(_) | DataType::LargeList(_)) {
            rebuild_list(child, rows, &|_| Ok(Fill::Keep))?
        } else {
            arrow::compute::take(child, &take_rows, None)?
        };
        children.push(new);
    }
    let nulls = s.nulls().map(|n| NullBuffer::from(rows.iter().map(|&r| n.is_valid(r)).collect::<Vec<_>>()));
    Ok(Arc::new(StructArray::try_new(fields.clone(), children, nulls)?))
}

/// A numpress-SLOF / -PIC row cut to `sel`: decoded, the kept values encoded again (SLOF with the
/// row's own fixed point) and checked to decode to what they decoded to before.
fn recode_bytes(bytes: &ArrayRef, codec: ByteCodec, sel: &[usize], n: usize) -> Result<ArrayRef> {
    let raw = bytes.as_primitive::<arrow::datatypes::UInt8Type>().values().to_vec();
    let mut values = Vec::new();
    match codec {
        ByteCodec::Slof => numpress_rs::decode_slof(&raw, &mut values),
        ByteCodec::Pic => numpress_rs::decode_pic(&raw, &mut values),
    }
    .map_err(|e| anyhow!("numpress: {e:?}"))?;
    if values.len() != n {
        bail!("a numpress byte column holds {} values where its chunk has {n} points", values.len());
    }
    let kept: Vec<f64> = sel.iter().map(|&p| values[p]).collect();
    let mut out = Vec::new();
    match codec {
        ByteCodec::Slof => {
            if raw.len() < 8 {
                bail!("a numpress-SLOF chunk of {} bytes", raw.len());
            }
            numpress_rs::encode_slof(&kept, &mut out, f64::from_be_bytes(raw[..8].try_into().unwrap()))
        }
        ByteCodec::Pic => numpress_rs::encode_pic(&kept, &mut out),
    }
    .map_err(|e| anyhow!("numpress: {e:?}"))?;
    let mut again = Vec::new();
    match codec {
        ByteCodec::Slof => numpress_rs::decode_slof(&out, &mut again),
        ByteCodec::Pic => numpress_rs::decode_pic(&out, &mut again),
    }
    .map_err(|e| anyhow!("numpress: {e:?}"))?;
    if again.len() != kept.len() || again.iter().zip(&kept).any(|(a, b)| a.to_bits() != b.to_bits()) {
        bail!("a numpress {codec:?} column, encoded again, does not decode to its kept values");
    }
    Ok(Arc::new(UInt8Array::from(out)))
}

fn build_struct(s: &StructArray, plans: &[RowPlan], roles: &[(String, Role)]) -> Result<StructArray> {
    let kept: Vec<&RowPlan> = plans.iter().filter(|p| !matches!(p.kind, PlanKind::Drop)).collect();
    let rows: Vec<usize> = kept.iter().map(|p| p.row).collect();
    let take_rows = UInt64Array::from(rows.iter().map(|&r| r as u64).collect::<Vec<_>>());
    let DataType::Struct(fields) = s.data_type() else { unreachable!() };
    let cut_of = |i: usize| match &kept[i].kind {
        PlanKind::Cut { sel, n, new } => Some((sel, *n, new)),
        _ => None,
    };
    let mut children = Vec::with_capacity(fields.len());
    for (f, child) in fields.iter().zip(s.columns()) {
        let role = &roles.iter().find(|(n, _)| n == f.name()).unwrap().1;
        let new: ArrayRef = match role {
            Role::Index | Role::Encoding | Role::Other => arrow::compute::take(child, &take_rows, None)?,
            Role::Start | Role::End => {
                let base = arrow::compute::cast(&arrow::compute::take(child, &take_rows, None)?, &DataType::Float64)?;
                let base = base.as_primitive::<Float64Type>();
                let values: Float64Array = (0..rows.len()).map(|i| match cut_of(i) {
                    Some((_, _, new)) => Some(if *role == Role::Start { new.start } else { new.end }),
                    None => base.is_valid(i).then(|| base.value(i)),
                }).collect();
                let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
                arrow::compute::cast_with_options(&(Arc::new(values) as ArrayRef), child.data_type(), &opts)?
            }
            Role::Main => rebuild_list(child, &rows, &|i| Ok(match cut_of(i) {
                None => Fill::Keep,
                Some((_, _, new)) => match (&new.values, &new.take) {
                    (Some(v), _) => Fill::New(v.clone()),
                    (None, Some(t)) => Fill::Take(t.clone(), None),
                    // A numpress or grid row stores no chunk values.
                    (None, None) => Fill::Keep,
                },
            }))?,
            Role::MainTransform => match child.data_type() {
                DataType::Struct(_) => rebuild_grid(child, &rows, &|i| Ok(match cut_of(i) {
                    Some((_, _, NewMain { grid_indices: Some(ix), .. })) => Fill::New(Arc::new(UInt32Array::from(ix.clone()))),
                    _ => Fill::Keep,
                }))?,
                _ => rebuild_list(child, &rows, &|i| Ok(match cut_of(i) {
                    Some((_, _, NewMain { numpress: Some(bytes), .. })) => Fill::New(Arc::new(UInt8Array::from(bytes.clone()))),
                    _ => Fill::Keep,
                }))?,
            },
            Role::Secondary => {
                let fill = |i: usize| Ok(match cut_of(i) {
                    Some((sel, n, _)) => Fill::Take(sel.clone(), Some(n)),
                    None => Fill::Keep,
                });
                match child.data_type() {
                    DataType::Struct(_) => rebuild_grid(child, &rows, &fill)?,
                    DataType::List(_) | DataType::LargeList(_) => rebuild_list(child, &rows, &fill)?,
                    _ => arrow::compute::take(child, &take_rows, None)?,
                }
            }
            Role::SecondaryBytes(codec) => rebuild_list(child, &rows, &|i| match cut_of(i) {
                Some((sel, n, _)) => match list_row(child, rows[i]) {
                    Some(bytes) => Ok(Fill::New(recode_bytes(&bytes, *codec, sel, n).with_context(|| format!("cutting {}", f.name()))?)),
                    None => Ok(Fill::Keep),
                },
                None => Ok(Fill::Keep),
            })?,
        };
        children.push(new);
    }
    let nulls = s.nulls().map(|n| NullBuffer::from(rows.iter().map(|&r| n.is_valid(r)).collect::<Vec<_>>()));
    Ok(StructArray::try_new(fields.clone(), children, nulls)?)
}

fn to_u64(a: &ArrayRef) -> Option<UInt64Array> {
    let out = arrow::compute::cast(a, &DataType::UInt64).ok()?;
    out.as_any().downcast_ref::<UInt64Array>().cloned()
}

/// `(index, ms_level)` of every spectrum in `spectra_metadata`'s batches (a row without a level is
/// left out: it takes the general range).
pub fn levels_of(batches: impl Iterator<Item = Result<RecordBatch>>) -> Result<HashMap<u64, u8>> {
    let mut out = HashMap::new();
    for batch in batches {
        let batch = batch?;
        let index = batch.column_by_name("index").and_then(to_u64)
            .ok_or_else(|| anyhow!("spectra_metadata has no integer `index` column"))?;
        let Some(level) = batch.column_by_name("ms_level") else { continue };
        let level = arrow::compute::cast(level, &DataType::UInt8)?;
        let level = level.as_primitive::<arrow::datatypes::UInt8Type>();
        for r in 0..batch.num_rows() {
            if index.is_valid(r) && level.is_valid(r) {
                out.insert(index.value(r), level.value(r));
            }
        }
    }
    Ok(out)
}

/// Apply the numpress fallbacks a cut reported to the plan's summaries ([`FacetPlan::apply_replacements`])
/// and keep its counts.
pub fn absorb(plan: &mut FacetPlan, outcome: &CutOutcome) {
    plan.apply_replacements(&outcome.replaced);
    plan.numpress_reencoded += outcome.numpress_reencoded;
    plan.numpress_max_error = plan.numpress_max_error.max(outcome.numpress_max_error);
}

/// Write what the cut changed into one batch of the flat `spectra_metadata` (before renumbering), for
/// each spectrum a facet's cut touched: its point counts (`number_of_data_points` from `spectra_data`,
/// `number_of_peaks` from `spectra_peaks`, or from `spectra_data` for a centroid spectrum stored
/// there), and — the writer's rule applied to what the cut left — the TIC, base peak and observed
/// m/z range of the kept profile points when there are any, else of the kept peaks, else none (TIC
/// 0). A per-point auxiliary array is cut with the points of the facet it belongs to. Untouched rows
/// are left exactly as they were.
pub fn refresh_metadata(batch: &RecordBatch, data: Option<&FacetPlan>, peaks: Option<&FacetPlan>) -> Result<RecordBatch> {
    let index = batch.column_by_name("index").and_then(to_u64)
        .ok_or_else(|| anyhow!("spectra_metadata has no integer `index` column"))?;
    fn get(p: Option<&FacetPlan>, i: u64) -> Option<&SpectrumPlan> {
        p.and_then(|p| p.get(i))
    }
    let touched: Vec<bool> = (0..batch.num_rows()).map(|r| {
        index.is_valid(r) && [data, peaks].iter().any(|p| get(*p, index.value(r)).is_some_and(|s| s.touched()))
    }).collect();
    if !touched.iter().any(|t| *t) {
        return Ok(batch.clone());
    }
    let mut cols = batch.columns().to_vec();
    let schema = batch.schema();
    let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
    // `Some(summary)` to write for row `r`, `None` to leave the row's summaries as they are.
    let summary = |r: usize| -> Option<Summary> {
        let i = index.value(r);
        let (d, p) = (get(data, i), get(peaks, i));
        let source = match (&d, &p) {
            (Some(d), _) if d.kept > 0 => d,
            (_, Some(p)) if p.kept > 0 => p,
            _ => return Some(Summary::default()),
        };
        // The source the writer chose for the source spectrum, untouched: its values stand.
        let unchanged_choice = d.as_ref().map_or(true, |d| d.kept > 0 || d.orig == 0);
        (source.touched() || !unchanged_choice).then(|| source.summary.clone())
    };
    let summaries: Vec<Option<Summary>> = (0..batch.num_rows()).map(|r| if touched[r] { summary(r) } else { None }).collect();
    let mut replace_f64 = |name: &str, value: &dyn Fn(&Summary) -> Option<f64>| -> Result<()> {
        let Ok(pos) = schema.index_of(name) else { return Ok(()) };
        let base = arrow::compute::cast(&cols[pos], &DataType::Float64)?;
        let base = base.as_primitive::<Float64Type>();
        let new: Float64Array = (0..batch.num_rows()).map(|r| match &summaries[r] {
            Some(s) => value(s),
            None => base.is_valid(r).then(|| base.value(r)),
        }).collect();
        cols[pos] = arrow::compute::cast_with_options(&(Arc::new(new) as ArrayRef), schema.field(pos).data_type(), &opts)?;
        Ok(())
    };
    replace_f64("total_ion_current", &|s| Some(s.tic))?;
    replace_f64("base_peak_mz", &|s| s.base.map(|b| b.0))?;
    replace_f64("base_peak_intensity", &|s| s.base.map(|b| b.1))?;
    replace_f64("lowest_observed_mz", &|s| s.lo.map(|v| v.0))?;
    replace_f64("highest_observed_mz", &|s| s.hi.map(|v| v.0))?;
    let ndp_null: Vec<bool> = match batch.column_by_name("number_of_data_points") {
        Some(c) => (0..batch.num_rows()).map(|r| c.is_null(r)).collect(),
        None => vec![true; batch.num_rows()],
    };
    let mut replace_u64 = |name: &str, value: &dyn Fn(usize) -> Option<u64>| -> Result<()> {
        let Ok(pos) = schema.index_of(name) else { return Ok(()) };
        let base = arrow::compute::cast(&cols[pos], &DataType::UInt64)?;
        let base = base.as_primitive::<arrow::datatypes::UInt64Type>();
        let new: UInt64Array = (0..batch.num_rows()).map(|r| {
            let old = base.is_valid(r).then(|| base.value(r));
            match touched[r].then(|| value(r)).flatten() {
                Some(v) if old.is_some() => Some(v),
                _ => old,
            }
        }).collect();
        cols[pos] = arrow::compute::cast_with_options(&(Arc::new(new) as ArrayRef), schema.field(pos).data_type(), &opts)?;
        Ok(())
    };
    replace_u64("number_of_data_points", &|r| get(data, index.value(r)).filter(|d| d.touched()).map(|d| d.kept))?;
    replace_u64("number_of_peaks", &|r| {
        let i = index.value(r);
        match get(peaks, i) {
            Some(p) => p.touched().then_some(p.kept),
            // A centroid spectrum the writer routed to spectra_data counts its points as peaks.
            None if ndp_null[r] => get(data, i).filter(|d| d.touched()).map(|d| d.kept),
            None => None,
        }
    })?;
    if let Ok(pos) = schema.index_of("auxiliary_arrays") {
        let lists = list_offsets(&cols[pos]);
        let needed = lists.is_none_or(|o| (0..batch.num_rows()).any(|r| touched[r] && cols[pos].is_valid(r) && o[r + 1] > o[r]));
        if needed {
            cols[pos] = cut_aux(&cols[pos], &index, &touched, data, peaks)?;
        }
    }
    Ok(RecordBatch::try_new(schema, cols)?)
}

/// Cut the per-point auxiliary arrays of the touched spectra. An array belongs to the facet the
/// writer took it from: `spectra_data` when the spectrum has profile points there (the writer keeps
/// that path's arrays when it writes both), else `spectra_peaks`. An array of one plain value per
/// point of that facet is cut with its points; one stored encoded is refused; one of another
/// length, or whose length the row does not state, pairs with no point and is kept whole, with a
/// warning.
fn cut_aux(col: &ArrayRef, index: &UInt64Array, touched: &[bool], data: Option<&FacetPlan>, peaks: Option<&FacetPlan>) -> Result<ArrayRef> {
    // 32-bit-offset lists (Draft 6 allows both widths) are cut as large ones and cast back.
    fn large_list_type(data_type: &DataType) -> DataType {
        let field = |f: &Arc<arrow::datatypes::Field>| Arc::new(f.as_ref().clone().with_data_type(large_list_type(f.data_type())));
        match data_type {
            DataType::List(item) | DataType::LargeList(item) => DataType::LargeList(field(item)),
            DataType::Struct(fields) => DataType::Struct(fields.iter().map(field).collect()),
            other => other.clone(),
        }
    }
    let storage = large_list_type(col.data_type());
    if &storage != col.data_type() {
        let large = arrow::compute::cast(col, &storage)?;
        let cut = cut_aux(&large, index, touched, data, peaks)?;
        return Ok(arrow::compute::cast(&cut, col.data_type())?);
    }
    let lists = col.as_list::<i64>();
    let offsets = lists.value_offsets();
    let first = offsets[0] as usize;
    let items_ref = lists.values().slice(first, offsets[lists.len()] as usize - first);
    let items = items_ref.as_struct();
    let (Some(bytes_col), Some(data_type), Some(compression)) =
        (items.column_by_name("data"), items.column_by_name("data_type"), items.column_by_name("compression"))
    else {
        bail!("auxiliary_arrays items lack data, data_type or compression");
    };
    let bytes_list = bytes_col.as_list::<i64>();
    let raw = bytes_list.values().as_primitive::<arrow::datatypes::UInt8Type>();
    let data_type = AnyCURIEArray::try_from(data_type).map_err(|_| anyhow!("auxiliary array data_type is not a CURIE"))?;
    let compression = AnyCURIEArray::try_from(compression).map_err(|_| anyhow!("auxiliary array compression is not a CURIE"))?;
    let DataType::LargeList(item) = bytes_list.data_type() else { bail!("auxiliary array data is not a large list") };
    let mut cut = LargeListBuilder::new(UInt8Builder::new()).with_field(item.clone());
    let mut counts: Vec<Option<i64>> = Vec::with_capacity(items.len());
    let item_counts = match items.column_by_name("items") {
        Some(c) => Some(arrow::compute::cast(c, &DataType::Int64)?.as_primitive::<arrow::datatypes::Int64Type>().clone()),
        None => None,
    };
    let window = bytes_list.value_offsets();
    for row in 0..lists.len() {
        let spectrum = index.value(row);
        // The owner: the profile facet when the spectrum has points there, else the peaks facet.
        let owner = data.and_then(|d| d.get(spectrum)).or_else(|| peaks.and_then(|p| p.get(spectrum)));
        for e in (offsets[row] as usize - first)..(offsets[row + 1] as usize - first) {
            let keep_whole = |cut: &mut LargeListBuilder<UInt8Builder>, counts: &mut Vec<Option<i64>>, values: &[u8]| {
                cut.values().append_slice(values);
                cut.append(true);
                counts.push(None);
            };
            if bytes_list.is_null(e) {
                cut.append_null();
                counts.push(None);
                continue;
            }
            let values = &raw.values()[window[e] as usize..window[e + 1] as usize];
            let Some(owner) = owner.filter(|o| touched[row] && o.touched()) else {
                keep_whole(&mut cut, &mut counts, values);
                continue;
            };
            let width = match data_type.value(e) {
                Some(t) if t == mzdata::curie!(MS:1000521) || t == mzdata::curie!(MS:1000519) => 4,
                Some(t) if t == mzdata::curie!(MS:1000523) || t == mzdata::curie!(MS:1000522) => 8,
                _ => 0,
            };
            let plain = width > 0 && compression.value(e) == Some(mzdata::curie!(MS:1000576));
            let count = item_counts.as_ref().and_then(|c| c.is_valid(e).then(|| c.value(e) as u64))
                .or_else(|| plain.then(|| values.len() as u64 / width as u64));
            match count {
                Some(c) if c == owner.orig => {}
                _ => {
                    log::warn!(
                        "spectrum {spectrum}: an auxiliary array of {} values against {} stored points is not one per \
                         point; --mz keeps it whole",
                        count.map_or("an unstated number of".to_string(), |c| c.to_string()),
                        owner.orig
                    );
                    keep_whole(&mut cut, &mut counts, values);
                    continue;
                }
            }
            if !plain || values.len() as u64 != owner.orig * width as u64 {
                bail!(
                    "spectrum {spectrum}: an auxiliary array of one value per point is stored encoded ({} bytes, type \
                     {:?}, compression {:?}), so --mz cannot cut it with the m/z",
                    values.len(), data_type.value(e), compression.value(e)
                );
            }
            for &(a, b) in &owner.ranges {
                cut.values().append_slice(&values[a as usize * width..b as usize * width]);
            }
            cut.append(true);
            counts.push(Some(owner.kept as i64));
        }
    }
    let mut items = items.clone();
    let pos = items.fields().iter().position(|f| f.name() == "data").unwrap();
    items = replace_child(&items, pos, Arc::new(cut.finish()))?;
    if let Some(pos) = items.fields().iter().position(|f| f.name() == "items") {
        let base = arrow::compute::cast(items.column(pos), &DataType::Int64)?;
        let base = base.as_primitive::<arrow::datatypes::Int64Type>();
        let new: arrow::array::Int64Array = (0..items.len()).map(|i| counts[i].or_else(|| base.is_valid(i).then(|| base.value(i)))).collect();
        let new = arrow::compute::cast(&(Arc::new(new) as ArrayRef), items.column(pos).data_type())?;
        items = replace_child(&items, pos, new)?;
    }
    let DataType::LargeList(field) = lists.data_type() else { unreachable!() };
    let offsets = OffsetBuffer::new(offsets.iter().map(|o| o - first as i64).collect::<Vec<i64>>().into());
    Ok(Arc::new(LargeListArray::try_new(field.clone(), offsets, Arc::new(items), lists.nulls().cloned())?))
}

fn replace_child(s: &StructArray, pos: usize, child: ArrayRef) -> Result<StructArray> {
    let DataType::Struct(fields) = s.data_type() else { bail!("not a struct") };
    let mut children = s.columns().to_vec();
    children[pos] = child;
    Ok(StructArray::try_new(fields.clone(), children, s.nulls().cloned())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_parse_and_resolve() {
        let r = MzRanges::parse(&["400-1200".into(), "2:100-2000".into(), "3:-500".into()]).unwrap().unwrap();
        assert_eq!(r.range_for(Some(1)), Some((400.0, 1200.0)));
        assert_eq!(r.range_for(Some(2)), Some((100.0, 2000.0)));
        assert_eq!(r.range_for(Some(3)), Some((0.0, 500.0)));
        assert_eq!(r.range_for(None), Some((400.0, 1200.0)));
        let only = MzRanges::parse(&["2:100-".into()]).unwrap().unwrap();
        assert_eq!(only.range_for(Some(1)), None);
        assert_eq!(only.range_for(Some(2)), Some((100.0, f64::INFINITY)));
        assert_eq!(MzRanges::parse(&["-500".into()]).unwrap().unwrap().all, Some((0.0, 500.0)));
        assert_eq!(MzRanges::parse(&["1e-3-5E2".into()]).unwrap().unwrap().all, Some((0.001, 500.0)));
        assert_eq!(MzRanges::parse(&["2:1.5e2-".into()]).unwrap().unwrap().levels[&2], (150.0, f64::INFINITY));
        for bad in ["5", "a-b", "900-100", "0:1-2", "x:1-2", "-1--2"] {
            assert!(MzRanges::parse(&[bad.to_string()]).is_err(), "{bad}");
        }
        assert!(MzRanges::parse(&["1-2".into(), "3-4".into()]).is_err());
        assert!(MzRanges::parse(&["2:1-2".into(), "2:3-4".into()]).is_err());
    }

    #[test]
    fn delta_decoding_from_a_kept_point_is_exact() {
        let deltas = Float64Array::from(vec![0.1, 0.3, 0.7, 1.1]);
        let all = decode_values::<Float64Type>(&deltas, 100.0, true, None);
        let tail = Float64Array::from(vec![0.7, 1.1]);
        let again = decode_values::<Float64Type>(&tail, all[2], true, None);
        assert_eq!(again, all[2..].to_vec());
    }

    /// A numpress-SLOF / -PIC intensity column is cut by decoding, selecting and encoding again:
    /// the kept values come back bit for bit.
    #[test]
    fn slof_and_pic_columns_are_cut_exactly() {
        let values: Vec<f64> = (0..40).map(|i| (i * i) as f64 * 37.5 + 1.0).collect();
        let mut slof = Vec::new();
        numpress_rs::encode_slof(&values, &mut slof, numpress_rs::optimal_slof_fixed_point(&values)).unwrap();
        let mut pic = Vec::new();
        numpress_rs::encode_pic(&values, &mut pic).unwrap();
        let sel: Vec<usize> = (5..17).chain(30..33).collect();
        for (codec, bytes) in [(ByteCodec::Slof, slof), (ByteCodec::Pic, pic)] {
            let mut before = Vec::new();
            match codec {
                ByteCodec::Slof => numpress_rs::decode_slof(&bytes, &mut before),
                ByteCodec::Pic => numpress_rs::decode_pic(&bytes, &mut before),
            }
            .unwrap();
            let out = recode_bytes(&(Arc::new(UInt8Array::from(bytes)) as ArrayRef), codec, &sel, values.len()).unwrap();
            let mut after = Vec::new();
            let raw = out.as_primitive::<arrow::datatypes::UInt8Type>().values().to_vec();
            match codec {
                ByteCodec::Slof => numpress_rs::decode_slof(&raw, &mut after),
                ByteCodec::Pic => numpress_rs::decode_pic(&raw, &mut after),
            }
            .unwrap();
            assert_eq!(after, sel.iter().map(|&p| before[p]).collect::<Vec<_>>(), "{codec:?}");
        }
    }

    /// Two intensity columns, each row's values in one of them: both are cut with the row.
    #[test]
    fn alternate_intensity_columns_are_cut_with_their_rows() {
        use arrow::datatypes::Field;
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
        let a = list(vec![Some(vec![1.0, 2.0, 3.0]), None]);
        let b = list(vec![None, Some(vec![4.0, 5.0, 6.0])]);
        let fields: arrow::datatypes::Fields = vec![Field::new("intensity", a.data_type().clone(), true), Field::new("intensity_b", b.data_type().clone(), true)].into();
        let s = StructArray::new(fields, vec![a, b], None);
        let roles = vec![("intensity".to_string(), Role::Secondary), ("intensity_b".to_string(), Role::Secondary)];
        let cut = |sel: Vec<usize>| NewMain { start: 0.0, end: 0.0, values: None, take: None, numpress: None, grid_indices: None, changed: None }.with_sel(sel);
        let plans = vec![RowPlan { row: 0, kind: cut(vec![1, 2]) }, RowPlan { row: 1, kind: cut(vec![0]) }];
        let out = build_struct(&s, &plans, &roles).unwrap();
        let get = |c: usize, r: usize| -> Option<Vec<f32>> {
            let l = out.column(c).as_list::<i64>();
            l.is_valid(r).then(|| l.value(r).as_primitive::<Float32Type>().values().to_vec())
        };
        assert_eq!((get(0, 0), get(1, 0)), (Some(vec![2.0, 3.0]), None));
        assert_eq!((get(0, 1), get(1, 1)), (None, Some(vec![4.0])));
    }

    impl NewMain {
        fn with_sel(self, sel: Vec<usize>) -> PlanKind {
            PlanKind::Cut { sel, n: 3, new: self }
        }
    }

    /// A delta row with null markers, cut so its kept run starts and ends on a marker, is encoded
    /// again from the values the reader fills in, and decodes to them bit for bit.
    #[test]
    fn a_cut_on_a_null_marker_reencodes_the_filled_values() {
        let model = RegressionDeltaModel::from(vec![0.01, 0.0]);
        // Points 100.0, 100.5, [null], [null], 102.0, 102.5: deltas with the markers' slots null.
        let stored: PrimitiveArray<Float64Type> = vec![Some(0.5), None, None, Some(102.0), Some(0.5)].into();
        let filled = decode_values::<Float64Type>(&stored, 100.0, true, Some(&model));
        assert_eq!(filled.len(), 6);
        let main: ArrayRef = {
            let mut b = LargeListBuilder::new(arrow::array::Float64Builder::new());
            for v in stored.iter() {
                b.values().append_option(v);
            }
            b.append(true);
            Arc::new(b.finish())
        };
        let d = Decoded { mz: filled.clone(), kind: Enc::Delta, has_nulls: true };
        let new = reencode_row(&d, &main, 0, &[2, 3, 4]).unwrap();
        let values = new.values.unwrap();
        let again = decode_values::<Float64Type>(values.as_primitive(), new.start, true, None);
        assert_eq!(again, filled[2..5].to_vec());
    }
}
