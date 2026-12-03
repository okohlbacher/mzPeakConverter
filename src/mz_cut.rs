//! `--mz`: keep only the points of each spectrum whose m/z lies in a range (the `.mzpeak → .mzpeak`
//! lane, [`crate::filter`]).
//!
//! The two spectrum signal facets (`spectra_data`, `spectra_peaks`) are cut point by point; every
//! other facet keeps its rows. Per layout:
//!
//! * **point**: one row per point, so a point outside its spectrum's range is a row left out. A
//!   point whose m/z the writer nulled (a zero-run marker) goes with its neighbours (below).
//! * **chunked**: a chunk row whose points all lie inside the range is copied as it is, one whose
//!   points all lie outside is left out, and only a chunk the range boundary crosses is decoded,
//!   cut, and encoded again with the encoding the row states:
//!   - `basic` (no compression) and `delta` without nulls: the kept points' stored values are taken
//!     as they are, the first kept point becoming the chunk's start. Delta decoding adds the
//!     stored differences up from the start, so starting from the first kept point's decoded value
//!     reproduces every later kept value bit for bit;
//!   - `delta` with null markers: re-encoded by the writer's own encoder
//!     ([`ChunkingStrategy::encode_arrow`]) from the decoded values, then decoded again and checked;
//!   - numpress-linear: the kept decoded values are compressed again with the chunk's OWN fixed
//!     point (read from its first eight bytes), so each value decodes to what it decoded to before
//!     (checked; a mismatch stops the run);
//!   - grid: the kept points' grid indices, re-delta-coded; the model is the row's.
//!
//!   Every per-point column beside the main axis (intensity, ion mobility, a secondary grid such as
//!   the timsTOF mobility indices) is cut to the same points, so the arrays stay in lockstep.
//!
//! The cut is told per spectrum ([`SpectrumCut`]): points before and after, the kept point ranges in
//! stored order, and the TIC, base peak and observed m/z range over the kept points — what
//! [`refresh_metadata`] writes into `spectra_metadata` for the spectra the cut changed.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, Float64Array, GenericListArray, LargeListArray,
    LargeListBuilder, OffsetSizeTrait, PrimitiveArray, StructArray, UInt8Array, UInt8Builder, UInt32Array,
    UInt64Array,
};
use arrow::buffer::{NullBuffer, OffsetBuffer};
use arrow::compute::filter_record_batch;
use arrow::datatypes::{DataType, Float32Type, Float64Type};
use arrow::record_batch::RecordBatch;
use parquet::file::metadata::ParquetMetaData;

use mzpeak_prototyping::chunk_series::{
    ChunkingStrategy, DELTA_ENCODE, GRID_ENCODING, NO_COMPRESSION, NUMPRESS_LINEAR,
};
use mzpeak_prototyping::grid::{GridEncoding, GridModelLike};
use mzpeak_prototyping::reader::visitor::AnyCURIEArray;

/// The `transformations` entry of an archive whose spectra lost points to `--mz`.
pub const TRANSFORMATION: &str = "mz-range-filter";

const MZ_ARRAY: &str = "MS:1000514";
const INTENSITY_ARRAY: &str = "MS:1000515";

/// `--mz MIN-MAX` (every MS level) and `--mz LEVEL:MIN-MAX` (that level, overriding the general one).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MzRanges {
    pub all: Option<(f64, f64)>,
    pub levels: BTreeMap<u8, (f64, f64)>,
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
            let (a, b) = range
                .split_once('-')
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

    /// Does any range depend on the MS level?
    pub fn per_level(&self) -> bool {
        !self.levels.is_empty()
    }

    /// `400-1200, ms2=100-2000`, for the processing entry.
    pub fn describe(&self) -> String {
        let fmt = |(a, b): (f64, f64)| format!("{a}-{b}");
        let mut parts: Vec<String> = self.all.map(|r| fmt(r)).into_iter().collect();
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

/// What the cut did to one spectrum in one signal facet.
#[derive(Debug, Clone, Default)]
pub struct SpectrumCut {
    /// Points stored before the cut.
    pub orig: u64,
    /// Points kept.
    pub kept: u64,
    /// The kept points as `[start, end)` positions in the spectrum's stored order.
    pub ranges: Vec<(u64, u64)>,
    /// Over the kept points: summed intensity, base peak `(m/z, intensity)`, lowest and highest m/z.
    pub tic: f64,
    pub base: Option<(f64, f64)>,
    pub lo: Option<f64>,
    pub hi: Option<f64>,
}

impl SpectrumCut {
    pub fn touched(&self) -> bool {
        self.kept != self.orig
    }

    fn keep_range(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        match self.ranges.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => self.ranges.push((start, end)),
        }
    }

    fn observe(&mut self, mz: Option<f64>, intensity: Option<f64>) {
        let i = intensity.unwrap_or(0.0);
        self.tic += i;
        if let Some(mz) = mz {
            self.lo = Some(self.lo.map_or(mz, |lo| lo.min(mz)));
            self.hi = Some(self.hi.map_or(mz, |hi| hi.max(mz)));
            if intensity.is_some() && self.base.is_none_or(|(_, b)| i > b) {
                self.base = Some((mz, i));
            }
        }
    }
}

/// The cut of one facet, per spectrum (by the index the facet had before any renumbering).
#[derive(Debug, Default)]
pub struct FacetCut {
    pub spectra: HashMap<u64, SpectrumCut>,
    /// Numpress chunks the cut had to compress under another fixed point, and the largest change
    /// that made to a kept m/z (every other kept m/z decodes bit for bit as before).
    pub numpress_reencoded: u64,
    pub numpress_max_error: f64,
}

impl FacetCut {
    pub fn points_removed(&self) -> u64 {
        self.spectra.values().map(|s| s.orig - s.kept).sum()
    }

    pub fn any(&self) -> bool {
        self.spectra.values().any(SpectrumCut::touched)
    }
}

/// The role of a signal column, from the facet's array index (the spec's way to resolve them), else
/// from its conventional name.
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
    /// A per-point array beside the main axis; `intensity` when it is the intensity array.
    Secondary { intensity: bool },
    /// A per-row value (not a list): copied with its row.
    Other,
}

/// Cuts one signal facet's batches ([`Cutter::cut`]) and tells what it did per spectrum.
pub struct Cutter<'a> {
    ranges: &'a MzRanges,
    levels: Option<&'a HashMap<u64, u8>>,
    field: String,
    chunked: bool,
    roles: Vec<(String, Role)>,
    state: RefCell<FacetCut>,
}

fn axis_index(footer: &ParquetMetaData, key: &str) -> Result<Option<serde_json::Value>> {
    footer.file_metadata().key_value_metadata().into_iter().flatten()
        .find(|kv| kv.key == key).and_then(|kv| kv.value.as_deref())
        .map(|json| serde_json::from_str(json).with_context(|| format!("reading {key}")))
        .transpose()
}

impl<'a> Cutter<'a> {
    /// For the spectrum signal facet whose struct column is `field` (`point` or `chunk`).
    pub fn new(
        footer: &ParquetMetaData,
        schema: &arrow::datatypes::Schema,
        field: &str,
        ranges: &'a MzRanges,
        levels: Option<&'a HashMap<u64, u8>>,
        member: &str,
    ) -> Result<Self> {
        let index = axis_index(footer, mzpeak_prototyping::constants::SPECTRUM_ARRAY_INDEX)?;
        let entries: Vec<serde_json::Value> = index.as_ref()
            .and_then(|i| i["entries"].as_array().cloned())
            .unwrap_or_default();
        let entry_of = |child: &str| entries.iter().find(|e| e["path"].as_str() == Some(&format!("{field}.{child}"))).cloned();
        let (_, root) = schema.column_with_name(field).ok_or_else(|| anyhow!("{member}: no `{field}` struct"))?;
        let DataType::Struct(children) = root.data_type() else { bail!("{member}: `{field}` is not a struct") };
        let chunked = field == "chunk" || children.iter().any(|c| c.name().ends_with("chunk_values"));
        let mut roles = Vec::new();
        for (i, child) in children.iter().enumerate() {
            let name = child.name().as_str();
            let entry = entry_of(name).or_else(|| {
                // The point layout's columns carry their role in the field metadata too.
                child.metadata().get("buffer_format").map(|f| serde_json::json!({
                    "buffer_format": f, "array_type": child.metadata().get("array_accession"),
                }))
            });
            let format = entry.as_ref().and_then(|e| e["buffer_format"].as_str()).unwrap_or("");
            let array = entry.as_ref().and_then(|e| e["array_type"].as_str()).unwrap_or("");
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
                Role::Main
            } else if chunked && format == "chunk_transform" && array == MZ_ARRAY {
                Role::MainTransform
            } else if chunked && format == "chunk_transform" && !matches!(child.data_type(), DataType::Struct(_)) {
                bail!(
                    "{member}: `{name}` stores the {array} array through a byte transform (numpress); --mz cuts \
                     plain and grid per-point arrays only"
                );
            } else if chunked && format.is_empty() && (name.contains("numpress") || name.ends_with("_grid")) && name.starts_with("mz") {
                Role::MainTransform
            } else if !chunked && array == MZ_ARRAY && matches!(format, "point" | "") {
                Role::Main
            } else if !chunked && format.is_empty() && name == "mz" {
                Role::Main
            } else if matches!(child.data_type(), DataType::List(_) | DataType::LargeList(_) | DataType::Struct(_)) || !chunked {
                Role::Secondary { intensity: array == INTENSITY_ARRAY || (array.is_empty() && name == "intensity") }
            } else {
                Role::Other
            };
            roles.push((name.to_string(), role));
        }
        if !roles.iter().any(|(_, r)| *r == Role::Main) {
            bail!("{member}: no m/z array found in `{field}`; --mz needs the spectra's m/z (MS:1000514)");
        }
        if chunked && !(roles.iter().any(|(_, r)| *r == Role::Start) && roles.iter().any(|(_, r)| *r == Role::End)
            && roles.iter().any(|(_, r)| *r == Role::Encoding))
        {
            bail!("{member}: the chunk layout lacks its chunk_start / chunk_end / chunk_encoding columns");
        }
        if !chunked {
            if let Some((name, _)) = roles.iter().find(|(_, r)| *r == Role::Main) {
                let t = children.iter().find(|c| c.name() == name).unwrap().data_type();
                if !matches!(t, DataType::Float32 | DataType::Float64) {
                    bail!("{member}: the point layout's m/z column `{name}` is {t}, not a float; --mz cannot cut it");
                }
            }
        }
        Ok(Self { ranges, levels, field: field.to_string(), chunked, roles, state: RefCell::new(FacetCut::default()) })
    }

    /// Start again (the re-encode retries a facet from its first batch).
    pub fn reset(&self) {
        *self.state.borrow_mut() = FacetCut::default();
    }

    pub fn finish(self) -> FacetCut {
        self.state.into_inner()
    }

    fn range_of(&self, spectrum: u64) -> Option<(f64, f64)> {
        let level = self.levels.and_then(|l| l.get(&spectrum).copied());
        self.ranges.range_for(level)
    }

    fn col(&self, s: &StructArray, role: &Role) -> Option<(String, ArrayRef)> {
        self.roles.iter().find(|(_, r)| r == role).map(|(n, _)| (n.clone(), s.column_by_name(n).unwrap().clone()))
    }

    /// Cut one batch (keyed by the source's spectrum indices: before any renumbering).
    pub fn cut(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        let pos = batch.schema().index_of(&self.field)?;
        let s = batch.column(pos).as_struct().clone();
        let out = if self.chunked { self.cut_chunks(&s)? } else { return self.cut_points(batch, &s) };
        let mut cols = batch.columns().to_vec();
        let rows = out.len();
        cols[pos] = Arc::new(out);
        if rows == batch.num_rows() || batch.num_columns() == 1 {
            let opts = arrow::array::RecordBatchOptions::new().with_row_count(Some(rows));
            return Ok(RecordBatch::try_new_with_options(batch.schema(), cols, &opts)?);
        }
        // Other top-level columns (none in a converter facet) would have to follow the kept rows.
        bail!("a signal facet with columns beside `{}` cannot be cut by --mz", self.field)
    }

    fn cut_points(&self, batch: &RecordBatch, s: &StructArray) -> Result<RecordBatch> {
        let index = to_u64(s.column(0)).ok_or_else(|| anyhow!("the spectrum index is not an integer column"))?;
        let (_, mz) = self.col(s, &Role::Main).unwrap();
        let mz = arrow::compute::cast(&mz, &DataType::Float64)?;
        let mz = mz.as_primitive::<Float64Type>();
        let intensity = self.intensity_values(s)?;
        let n = s.len();
        // Point-wise keep, a null m/z (a zero-run marker) following the nearest point with an m/z
        // of the same spectrum in this batch (before it, else after it).
        let known: Vec<Option<bool>> = (0..n).map(|r| {
            let range = self.range_of(index.value(r));
            mz.is_valid(r).then(|| range.is_none_or(|(lo, hi)| mz.value(r) >= lo && mz.value(r) <= hi))
        }).collect();
        let mut keep = vec![true; n];
        for r in 0..n {
            keep[r] = match known[r] {
                Some(k) => k,
                None => {
                    let same = |j: usize| index.value(j) == index.value(r);
                    let before = (0..r).rev().take_while(|&j| same(j)).find_map(|j| known[j]);
                    let after = (r + 1..n).take_while(|&j| same(j)).find_map(|j| known[j]);
                    match (before, after) {
                        (Some(b), Some(a)) => a && b,
                        (Some(k), None) | (None, Some(k)) => k,
                        (None, None) => true,
                    }
                }
            };
        }
        let mut state = self.state.borrow_mut();
        for r in 0..n {
            let spectrum = index.value(r);
            let cut = state.spectra.entry(spectrum).or_default();
            let at = cut.orig;
            cut.orig += 1;
            if keep[r] {
                cut.kept += 1;
                cut.keep_range(at, at + 1);
                cut.observe(mz.is_valid(r).then(|| mz.value(r)), intensity.as_ref().and_then(|i| i[r]));
            }
        }
        drop(state);
        if keep.iter().all(|k| *k) {
            return Ok(batch.clone());
        }
        Ok(filter_record_batch(batch, &BooleanArray::from(keep))?)
    }

    /// The intensity array's values as f64 (a chunk layout's list flattened: indexed by its offsets).
    fn intensity_values(&self, s: &StructArray) -> Result<Option<Vec<Option<f64>>>> {
        let Some((name, col)) = self.col(s, &Role::Secondary { intensity: true }) else { return Ok(None) };
        let values = match col.data_type() {
            DataType::LargeList(_) => col.as_list::<i64>().values().clone(),
            DataType::List(_) => col.as_list::<i32>().values().clone(),
            DataType::Struct(_) => bail!("the intensity array `{name}` is grid-encoded; --mz cannot total it"),
            _ => col,
        };
        if !values.data_type().is_numeric() {
            bail!("the intensity array `{name}` is {}, not numeric", values.data_type());
        }
        let values = arrow::compute::cast(&values, &DataType::Float64)?;
        Ok(Some(values.as_primitive::<Float64Type>().iter().collect()))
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
        let transforms: Vec<(String, ArrayRef)> = self.roles.iter().filter(|(_, r)| *r == Role::MainTransform)
            .map(|(n, _)| (n.clone(), s.column_by_name(n).unwrap().clone())).collect();
        let numpress = transforms.iter().find(|(_, c)| matches!(c.data_type(), DataType::LargeList(f) | DataType::List(f) if f.data_type() == &DataType::UInt8));
        let grid = transforms.iter().find(|(_, c)| matches!(c.data_type(), DataType::Struct(_)));
        // The intensity list: its length is the row's point count.
        let (_, intensity_col) = self.col(s, &Role::Secondary { intensity: true })
            .ok_or_else(|| anyhow!("the chunk layout has no intensity array to count its points by"))?;
        let int_offsets = list_offsets(&intensity_col).ok_or_else(|| anyhow!("the intensity array is not a list"))?;
        let intensity = self.intensity_values(s)?.unwrap();

        let mut plans: Vec<RowPlan> = Vec::with_capacity(n_rows);
        let mut state = self.state.borrow_mut();
        for row in 0..n_rows {
            let spectrum = index.value(row);
            let (a, b) = (int_offsets[row] as usize, int_offsets[row + 1] as usize);
            let n = b - a;
            let cut = state.spectra.entry(spectrum).or_default();
            let at = cut.orig;
            cut.orig += n as u64;
            let range = self.range_of(spectrum);
            // An absent chunk (null bounds) carries no point.
            let (Some(start_v), Some(end_v)) = (starts.is_valid(row).then(|| starts.value(row)), ends.is_valid(row).then(|| ends.value(row))) else {
                cut.kept += n as u64;
                cut.keep_range(at, at + n as u64);
                plans.push(RowPlan::keep(row));
                continue;
            };
            let Some((lo, hi)) = range else {
                // Not cut: count the row's points as kept.
                cut.kept += n as u64;
                cut.keep_range(at, at + n as u64);
                plans.push(RowPlan::keep(row));
                continue;
            };
            if n == 0 {
                plans.push(RowPlan::keep(row));
                continue;
            }
            // Every row of a spectrum with a range is decoded: the summaries of a spectrum the cut
            // changes are taken over all its kept points.
            let enc = encodings[row];
            let decoded = decode_row(&main, numpress.map(|(_, c)| c), grid.map(|(_, c)| c), enc, row, start_v, end_v, n)
                .with_context(|| format!("decoding the m/z chunk of spectrum {spectrum} (row {row}, {main_name})"))?;
            let keep = keep_mask(&decoded.mz, lo, hi);
            let first = keep.iter().position(|k| *k);
            let last = keep.iter().rposition(|k| *k);
            let (Some(first), Some(last)) = (first, last) else {
                plans.push(RowPlan { row, kind: PlanKind::Drop });
                continue;
            };
            if keep[first..=last].iter().any(|k| !*k) {
                bail!(
                    "spectrum {spectrum}: the m/z of a chunk are not in ascending order, so its points in \
                     {lo}-{hi} are not one run; --mz cannot cut it"
                );
            }
            cut.kept += (last + 1 - first) as u64;
            cut.keep_range(at + first as u64, at + last as u64 + 1);
            for p in first..=last {
                cut.observe(decoded.mz[p], intensity[a + p]);
            }
            if first == 0 && last + 1 == n {
                plans.push(RowPlan::keep(row));
                continue;
            }
            let new = reencode_row(&decoded, &main, row, first, last + 1)
                .with_context(|| format!("re-encoding the m/z chunk of spectrum {spectrum} (row {row})"))?;
            if let Some(error) = new.reencoded_error {
                state.numpress_reencoded += 1;
                state.numpress_max_error = state.numpress_max_error.max(error);
            }
            plans.push(RowPlan { row, kind: PlanKind::Cut { first, end: last + 1, n, new } });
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
    /// Keep points `first..end` of the row; `new` holds the re-encoded main axis.
    Cut { first: usize, end: usize, n: usize, new: NewMain },
}

/// The re-encoded main axis of a cut row.
struct NewMain {
    start: f64,
    end: f64,
    /// Replacement `chunk_values` list content, or `None` to take the kept positions from the source.
    values: Option<ArrayRef>,
    /// Positions of the source `chunk_values` to keep, when `values` is `None`.
    take: Option<(usize, usize)>,
    numpress: Option<Vec<u8>>,
    grid_indices: Option<Vec<u32>>,
    /// A numpress chunk that could not keep its fixed point: the largest change of a kept m/z.
    reencoded_error: Option<f64>,
}

struct Decoded {
    /// One per point; `None` for a null-marked point.
    mz: Vec<Option<f64>>,
    kind: Enc,
    /// Delta / basic: whether the stored values hold null markers.
    has_nulls: bool,
}

enum Enc {
    Basic,
    Delta,
    Numpress { fixed_point: f64 },
    Grid { model: GridEncoding, indices: Vec<u32> },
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

/// Decode one chunk row's main axis to one m/z per point.
#[allow(clippy::too_many_arguments)]
fn decode_row(
    main: &ArrayRef,
    numpress: Option<&ArrayRef>,
    grid: Option<&ArrayRef>,
    enc: mzdata::params::CURIE,
    row: usize,
    start: f64,
    end: f64,
    n: usize,
) -> Result<Decoded> {
    let check = |mz: Vec<Option<f64>>, kind: Enc, has_nulls: bool| -> Result<Decoded> {
        if mz.len() != n {
            bail!("the main axis decodes to {} values for {n} points", mz.len());
        }
        Ok(Decoded { mz, kind, has_nulls })
    };
    match enc {
        e if e == NO_COMPRESSION || e == DELTA_ENCODE => {
            let values = list_row(main, row).unwrap_or_else(|| arrow::array::new_empty_array(&DataType::Float64));
            let has_nulls = values.null_count() > 0;
            let delta = e == DELTA_ENCODE;
            let mz: Vec<Option<f64>> = match values.data_type() {
                DataType::Float64 => decode_values::<Float64Type>(values.as_primitive(), start, delta),
                DataType::Float32 => decode_values::<Float32Type>(values.as_primitive(), start, delta),
                DataType::Null => vec![Some(start)],
                t => bail!("chunk values of type {t} are not supported"),
            };
            check(mz, if delta { Enc::Delta } else { Enc::Basic }, has_nulls)
        }
        e if e == NUMPRESS_LINEAR => {
            let bytes = numpress.and_then(|c| list_row(c, row)).ok_or_else(|| anyhow!("a numpress row without its bytes"))?;
            let bytes = bytes.as_primitive::<arrow::datatypes::UInt8Type>().values().to_vec();
            if bytes.len() < 8 {
                bail!("a numpress chunk of {} bytes", bytes.len());
            }
            let fixed_point = f64::from_be_bytes(bytes[..8].try_into().unwrap());
            let values = numpress_rs::numpress_decompress(&bytes).map_err(|e| anyhow!("numpress: {e:?}"))?;
            // A zero inside a numpress payload was an older writer's null marker.
            let mz = values.iter().enumerate().map(|(i, &v)| (v != 0.0 || i == 0 || i + 1 == values.len()).then_some(v)).collect();
            let _ = end;
            check(mz, Enc::Numpress { fixed_point }, false)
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
            let mz = indices.iter().map(|&i| Some(model.from_index(i))).collect();
            check(mz, Enc::Grid { model, indices }, false)
        }
        other => bail!("chunk encoding {other} is not supported by --mz"),
    }
}

/// Basic: the start point, then the stored values. Delta: the start, then the running sum in the
/// stored type (as the reader adds them up); with null markers, the writer's null-delta decoding.
fn decode_values<T>(values: &PrimitiveArray<T>, start: f64, delta: bool) -> Vec<Option<f64>>
where
    T: arrow::datatypes::ArrowPrimitiveType,
    T::Native: num_traits::Float + Into<f64>,
    PrimitiveArray<T>: From<Vec<Option<T::Native>>>,
{
    let start_n: T::Native = num_traits::NumCast::from(start).unwrap();
    if !delta {
        let mut out = vec![Some(start)];
        out.extend(values.iter().map(|v| v.map(Into::into)));
        return out;
    }
    if values.null_count() > 0 {
        let decoded = mzpeak_prototyping::filter::null_delta_decode(values, start_n);
        return decoded.iter().map(|v| v.map(Into::into)).collect();
    }
    let mut state = start_n;
    let mut out = Vec::with_capacity(values.len() + 1);
    out.push(Some(state.into()));
    for v in values.values().iter() {
        state = state + *v;
        out.push(Some(state.into()));
    }
    out
}

/// Which points of a row a range keeps; a null-marked point follows its neighbours (kept when the
/// known points on both sides are, or the one side there is).
fn keep_mask(mz: &[Option<f64>], lo: f64, hi: f64) -> Vec<bool> {
    let known: Vec<Option<bool>> = mz.iter().map(|v| v.map(|v| v >= lo && v <= hi)).collect();
    (0..mz.len()).map(|p| match known[p] {
        Some(k) => k,
        None => {
            let before = known[..p].iter().rev().find_map(|k| *k);
            let after = known[p + 1..].iter().find_map(|k| *k);
            match (before, after) {
                (Some(b), Some(a)) => a && b,
                (Some(k), None) | (None, Some(k)) => k,
                (None, None) => false,
            }
        }
    }).collect()
}

/// Encode points `first..end` of a decoded row again, as the row's own encoding.
fn reencode_row(d: &Decoded, main: &ArrayRef, row: usize, first: usize, end: usize) -> Result<NewMain> {
    let kept = &d.mz[first..end];
    let (Some(start), Some(last)) = (kept[0], kept[kept.len() - 1]) else {
        bail!("a cut chunk starts or ends on a null-marked point");
    };
    let blank = NewMain { start, end: last, values: None, take: None, numpress: None, grid_indices: None, reencoded_error: None };
    match &d.kind {
        // The stored values of points first+1..end are values first..end-1: taken as they are.
        Enc::Basic => Ok(NewMain { take: Some((first, end - 1)), ..blank }),
        Enc::Delta if !d.has_nulls => Ok(NewMain { take: Some((first, end - 1)), ..blank }),
        Enc::Delta => {
            let values = list_row(main, row).unwrap();
            let (new_start, new_end, deltas) = match values.data_type() {
                DataType::Float64 => {
                    let arr: PrimitiveArray<Float64Type> = kept.iter().copied().collect();
                    ChunkingStrategy::Delta { chunk_size: 0.0 }.encode_arrow(&arr)
                }
                DataType::Float32 => {
                    let arr: PrimitiveArray<Float32Type> = kept.iter().map(|v| v.map(|v| v as f32)).collect();
                    ChunkingStrategy::Delta { chunk_size: 0.0 }.encode_arrow(&arr)
                }
                t => bail!("delta values of type {t}"),
            };
            // Decode again: the kept points must come back as they were.
            let again: Vec<Option<f64>> = match deltas.data_type() {
                DataType::Float64 => decode_values::<Float64Type>(deltas.as_primitive(), new_start, true),
                _ => decode_values::<Float32Type>(deltas.as_primitive(), new_start, true),
            };
            if again.len() != kept.len() || again.iter().zip(kept).any(|(a, b)| a.map(f64::to_bits) != b.map(f64::to_bits) && b.is_some()) {
                bail!("the re-encoded delta chunk does not decode to its kept m/z");
            }
            Ok(NewMain { start: new_start, end: new_end, values: Some(deltas), ..blank })
        }
        Enc::Numpress { fixed_point } => {
            let values: Vec<f64> = kept.iter().map(|v| v.unwrap_or(0.0)).collect();
            let compress = |fp: f64| -> Result<(Vec<u8>, Vec<f64>)> {
                let bytes = numpress_rs::numpress_compress(&values, fp).map_err(|e| anyhow!("numpress: {e:?}"))?;
                let again = numpress_rs::numpress_decompress(&bytes).map_err(|e| anyhow!("numpress: {e:?}"))?;
                Ok((bytes, again))
            };
            // The chunk's own fixed point: each kept value is an integer over it, so it encodes to
            // the same integer and decodes to the same value.
            let (bytes, again) = compress(*fixed_point)?;
            if again.len() == values.len() && again.iter().zip(&values).all(|(a, b)| a.to_bits() == b.to_bits()) {
                return Ok(NewMain { start: again[0], end: again[again.len() - 1], numpress: Some(bytes), ..blank });
            }
            // A run that starts later than the chunk's can overflow the codec's integers at that
            // fixed point (a chunk near m/z 0 with the largest fixed point). The writer's own choice
            // for the kept values then, its error against the archive's values measured and checked
            // against the codec's bound.
            let fp = numpress_rs::optimal_scaling(&values);
            let fp = if fp.is_finite() && fp > 0.0 { fp } else { 1.0 };
            let (bytes, again) = compress(fp)?;
            let largest = values.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            let error = again.iter().zip(&values).fold(0.0f64, |m, (a, b)| m.max((a - b).abs()));
            if again.len() != values.len() || error > crate::fidelity::numpress_bound(fp, largest) {
                bail!("the numpress chunk could not be compressed again within the codec's bound (fixed points {fixed_point} and {fp})");
            }
            Ok(NewMain { start: again[0], end: again[again.len() - 1], numpress: Some(bytes), reencoded_error: Some(error), ..blank })
        }
        Enc::Grid { model, indices } => {
            let kept = &indices[first..end];
            let mut deltas = Vec::with_capacity(kept.len());
            deltas.push(kept[0]);
            deltas.extend(kept.windows(2).map(|w| w[1] - w[0]));
            Ok(NewMain { start: model.from_index(kept[0]), end: model.from_index(kept[kept.len() - 1]), grid_indices: Some(deltas), ..blank })
        }
    }
}

/// What a list column's output row holds.
enum Fill {
    /// The source row as it is.
    Keep,
    /// Positions `a..b` of the source row, which must hold `n` values when `n` is given (one per
    /// point of the chunk).
    Take(usize, usize, Option<usize>),
    /// New content.
    New(ArrayRef),
}

/// Rebuild a list column for the output rows: `fill(i)` says what output row `i` (source row
/// `rows[i]`) holds. The list's field, offset width and row nulls are kept.
fn rebuild_list(col: &ArrayRef, rows: &[usize], fill: &dyn Fn(usize) -> Fill) -> Result<ArrayRef> {
    match col.data_type() {
        DataType::LargeList(_) => rebuild_list_of::<i64>(col.as_list::<i64>(), rows, fill),
        DataType::List(_) => rebuild_list_of::<i32>(col.as_list::<i32>(), rows, fill),
        t => bail!("expected a list column, found {t}"),
    }
}

fn rebuild_list_of<O: OffsetSizeTrait>(list: &GenericListArray<O>, rows: &[usize], fill: &dyn Fn(usize) -> Fill) -> Result<ArrayRef> {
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
            match fill(i) {
                Fill::Keep => take.extend((a..b).map(|v| v as u64)),
                Fill::Take(p, q, n) => {
                    if q > b - a || p > q || n.is_some_and(|n| n != b - a) {
                        bail!("a per-point column holds {} values where its chunk has {} points", b - a, n.unwrap_or(q));
                    }
                    take.extend((a + p..a + q).map(|v| v as u64));
                }
                Fill::New(arr) => {
                    let arr = if arr.data_type() == values.data_type() {
                        arr
                    } else {
                        let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
                        arrow::compute::cast_with_options(&arr, values.data_type(), &opts)
                            .context("a re-encoded value does not fit the column's type")?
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
fn rebuild_grid(col: &ArrayRef, rows: &[usize], fill: &dyn Fn(usize) -> Fill) -> Result<ArrayRef> {
    let s = col.as_struct();
    let DataType::Struct(fields) = s.data_type() else { unreachable!() };
    let take_rows = UInt64Array::from(rows.iter().map(|&r| r as u64).collect::<Vec<_>>());
    let mut children = Vec::with_capacity(fields.len());
    for (f, child) in fields.iter().zip(s.columns()) {
        let new = if f.name() == "indices" {
            rebuild_list(child, rows, fill)?
        } else if matches!(child.data_type(), DataType::List(_) | DataType::LargeList(_)) {
            rebuild_list(child, rows, &|_| Fill::Keep)?
        } else {
            arrow::compute::take(child, &take_rows, None)?
        };
        children.push(new);
    }
    let nulls = s.nulls().map(|n| NullBuffer::from(rows.iter().map(|&r| n.is_valid(r)).collect::<Vec<_>>()));
    Ok(Arc::new(StructArray::try_new(fields.clone(), children, nulls)?))
}

fn build_struct(s: &StructArray, plans: &[RowPlan], roles: &[(String, Role)]) -> Result<StructArray> {
    let kept: Vec<&RowPlan> = plans.iter().filter(|p| !matches!(p.kind, PlanKind::Drop)).collect();
    let rows: Vec<usize> = kept.iter().map(|p| p.row).collect();
    let take_rows = UInt64Array::from(rows.iter().map(|&r| r as u64).collect::<Vec<_>>());
    let DataType::Struct(fields) = s.data_type() else { unreachable!() };
    let cut_of = |i: usize| match &kept[i].kind {
        PlanKind::Cut { first, end, n, new } => Some((*first, *end, *n, new)),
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
                    Some((_, _, _, new)) => Some(if *role == Role::Start { new.start } else { new.end }),
                    None => base.is_valid(i).then(|| base.value(i)),
                }).collect();
                let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
                arrow::compute::cast_with_options(&(Arc::new(values) as ArrayRef), child.data_type(), &opts)?
            }
            Role::Main => rebuild_list(child, &rows, &|i| match cut_of(i) {
                None => Fill::Keep,
                Some((_, _, _, new)) => match (&new.values, new.take) {
                    (Some(v), _) => Fill::New(v.clone()),
                    (None, Some((a, b))) => Fill::Take(a, b, None),
                    // A numpress or grid row stores no chunk values.
                    (None, None) => Fill::Keep,
                },
            })?,
            Role::MainTransform => match child.data_type() {
                DataType::Struct(_) => rebuild_grid(child, &rows, &|i| match cut_of(i) {
                    Some((_, _, _, NewMain { grid_indices: Some(ix), .. })) => Fill::New(Arc::new(UInt32Array::from(ix.clone()))),
                    _ => Fill::Keep,
                })?,
                _ => rebuild_list(child, &rows, &|i| match cut_of(i) {
                    Some((_, _, _, NewMain { numpress: Some(bytes), .. })) => Fill::New(Arc::new(UInt8Array::from(bytes.clone()))),
                    _ => Fill::Keep,
                })?,
            },
            Role::Secondary { .. } => {
                let fill = |i: usize| match cut_of(i) {
                    Some((a, b, n, _)) => Fill::Take(a, b, Some(n)),
                    None => Fill::Keep,
                };
                match child.data_type() {
                    DataType::Struct(_) => rebuild_grid(child, &rows, &fill)?,
                    DataType::List(_) | DataType::LargeList(_) => rebuild_list(child, &rows, &fill)?,
                    _ => arrow::compute::take(child, &take_rows, None)?,
                }
            }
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

/// `(index, ms_level)` of every spectrum in `spectra_metadata`'s batches.
pub fn levels_of(batches: impl Iterator<Item = Result<RecordBatch>>) -> Result<HashMap<u64, u8>> {
    let mut out = HashMap::new();
    for batch in batches {
        let batch = batch?;
        let index = batch.column_by_name("index").and_then(to_u64)
            .ok_or_else(|| anyhow!("spectra_metadata has no integer `index` column"))?;
        let Some(level) = batch.column_by_name("ms_level") else {
            bail!("--mz LEVEL:MIN-MAX needs the `ms_level` column of spectra_metadata, which this archive lacks");
        };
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

/// Write what the cut changed into one batch of the flat `spectra_metadata` (before renumbering):
/// for each spectrum a facet's cut touched, its point count (`number_of_data_points` from
/// `spectra_data`, `number_of_peaks` from `spectra_peaks`, or `number_of_peaks` from `spectra_data`
/// for a centroid spectrum stored there), and its total ion current, base peak and observed m/z
/// range over the kept points of the facet its summaries come from (the profile data where the
/// spectrum has any, else its peaks: the writer's rule). A per-point auxiliary array is cut with the
/// points of the facet whose point count it has. Untouched rows are left exactly as they were.
pub fn refresh_metadata(batch: &RecordBatch, data: Option<&FacetCut>, peaks: Option<&FacetCut>) -> Result<RecordBatch> {
    let index = batch.column_by_name("index").and_then(to_u64)
        .ok_or_else(|| anyhow!("spectra_metadata has no integer `index` column"))?;
    fn get(cut: Option<&FacetCut>, i: u64) -> Option<&SpectrumCut> {
        cut.and_then(|c| c.spectra.get(&i)).filter(|c| c.orig > 0)
    }
    let touched: Vec<bool> = (0..batch.num_rows()).map(|r| {
        index.is_valid(r) && [data, peaks].iter().any(|c| get(*c, index.value(r)).is_some_and(SpectrumCut::touched))
    }).collect();
    if !touched.iter().any(|t| *t) {
        return Ok(batch.clone());
    }
    let mut cols = batch.columns().to_vec();
    let schema = batch.schema();
    let opts = arrow::compute::CastOptions { safe: false, ..Default::default() };
    // Replace column `name` (as f64 or u64 values) on the touched rows by `value(row)`.
    let mut replace_f64 = |name: &str, value: &dyn Fn(usize) -> Option<Option<f64>>| -> Result<()> {
        let Ok(pos) = schema.index_of(name) else { return Ok(()) };
        let base = arrow::compute::cast(&cols[pos], &DataType::Float64)?;
        let base = base.as_primitive::<Float64Type>();
        let new: Float64Array = (0..batch.num_rows()).map(|r| match touched[r].then(|| value(r)).flatten() {
            Some(v) => v,
            None => base.is_valid(r).then(|| base.value(r)),
        }).collect();
        cols[pos] = arrow::compute::cast_with_options(&(Arc::new(new) as ArrayRef), schema.field(pos).data_type(), &opts)?;
        Ok(())
    };
    let summary = |r: usize| -> Option<&SpectrumCut> {
        let i = index.value(r);
        match get(data, i) {
            Some(d) => d.touched().then_some(d),
            None => get(peaks, i).filter(|p| p.touched()),
        }
    };
    replace_f64("total_ion_current", &|r| summary(r).map(|s| Some(s.tic)))?;
    replace_f64("base_peak_mz", &|r| summary(r).map(|s| s.base.map(|b| b.0)))?;
    replace_f64("base_peak_intensity", &|r| summary(r).map(|s| s.base.map(|b| b.1)))?;
    replace_f64("lowest_observed_mz", &|r| summary(r).map(|s| s.lo))?;
    replace_f64("highest_observed_mz", &|r| summary(r).map(|s| s.hi))?;
    let mut replace_u64 = |name: &str, value: &dyn Fn(usize, bool) -> Option<u64>| -> Result<()> {
        let Ok(pos) = schema.index_of(name) else { return Ok(()) };
        let base = arrow::compute::cast(&cols[pos], &DataType::UInt64)?;
        let base = base.as_primitive::<arrow::datatypes::UInt64Type>();
        let new: UInt64Array = (0..batch.num_rows()).map(|r| {
            let old = base.is_valid(r).then(|| base.value(r));
            match touched[r].then(|| value(r, old.is_some())).flatten() {
                Some(v) if old.is_some() => Some(v),
                _ => old,
            }
        }).collect();
        cols[pos] = arrow::compute::cast_with_options(&(Arc::new(new) as ArrayRef), schema.field(pos).data_type(), &opts)?;
        Ok(())
    };
    let ndp_null: Vec<bool> = match batch.column_by_name("number_of_data_points") {
        Some(c) => (0..batch.num_rows()).map(|r| c.is_null(r)).collect(),
        None => vec![true; batch.num_rows()],
    };
    replace_u64("number_of_data_points", &|r, _| get(data, index.value(r)).filter(|d| d.touched()).map(|d| d.kept))?;
    replace_u64("number_of_peaks", &|r, _| {
        let i = index.value(r);
        match get(peaks, i) {
            Some(p) => p.touched().then_some(p.kept),
            // A centroid spectrum the writer routed to spectra_data counts its points as peaks.
            None if ndp_null[r] => get(data, i).filter(|d| d.touched()).map(|d| d.kept),
            None => None,
        }
    })?;
    if let Ok(pos) = schema.index_of("auxiliary_arrays") {
        // Only a touched spectrum with an auxiliary array needs one cut.
        let lists = list_offsets(&cols[pos]);
        let needed = lists.is_none_or(|o| (0..batch.num_rows()).any(|r| touched[r] && cols[pos].is_valid(r) && o[r + 1] > o[r]));
        if needed {
            cols[pos] = cut_aux(&cols[pos], &index, &touched, data, peaks)?;
        }
    }
    Ok(RecordBatch::try_new(schema, cols)?)
}

/// Cut the per-point auxiliary arrays of the touched spectra: each array, one plain value per point,
/// with the kept points of the facet whose stored point count it has (`spectra_data` first). One
/// that matches neither, or that is encoded, stops the run: kept whole it would pair its values
/// with the wrong points.
fn cut_aux(col: &ArrayRef, index: &UInt64Array, touched: &[bool], data: Option<&FacetCut>, peaks: Option<&FacetCut>) -> Result<ArrayRef> {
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
    let large = match col.data_type() {
        DataType::LargeList(_) => col.clone(),
        _ => bail!("auxiliary_arrays is {}, not a list", col.data_type()),
    };
    let lists = large.as_list::<i64>();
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
        let facets: Vec<&SpectrumCut> = [data, peaks].into_iter().flatten().filter_map(|c| c.spectra.get(&spectrum)).filter(|c| c.orig > 0).collect();
        for e in (offsets[row] as usize - first)..(offsets[row + 1] as usize - first) {
            if bytes_list.is_null(e) {
                cut.append_null();
                counts.push(None);
                continue;
            }
            let values = &raw.values()[window[e] as usize..window[e + 1] as usize];
            let width = match data_type.value(e) {
                Some(t) if t == mzdata::curie!(MS:1000521) || t == mzdata::curie!(MS:1000519) => 4,
                Some(t) if t == mzdata::curie!(MS:1000523) || t == mzdata::curie!(MS:1000522) => 8,
                _ => 0,
            };
            if !touched[row] {
                cut.values().append_slice(values);
                cut.append(true);
                counts.push(None);
                continue;
            }
            let plain = width > 0 && compression.value(e) == Some(mzdata::curie!(MS:1000576));
            // Its value count: the `items` the writer states, else the plain bytes over the width.
            let count = item_counts.as_ref().and_then(|c| c.is_valid(e).then(|| c.value(e) as u64))
                .or_else(|| plain.then(|| values.len() as u64 / width as u64));
            let Some(facet) = facets.iter().find(|c| count == Some(c.orig)) else {
                // Not one value per stored point (the writer keeps an array of another length than
                // the m/z here): it pairs with no point, and is kept whole.
                log::warn!(
                    "spectrum {spectrum}: an auxiliary array of {} values is not one per stored point; --mz keeps it whole",
                    count.map_or("an unknown number of".to_string(), |c| c.to_string())
                );
                cut.values().append_slice(values);
                cut.append(true);
                counts.push(None);
                continue;
            };
            if !plain || values.len() as u64 != facet.orig * width as u64 {
                bail!(
                    "spectrum {spectrum}: an auxiliary array of one value per point is stored encoded ({} bytes, type \
                     {:?}, compression {:?}), so --mz cannot cut it with the m/z",
                    values.len(), data_type.value(e), compression.value(e)
                );
            }
            if !facet.touched() {
                cut.values().append_slice(values);
                cut.append(true);
                counts.push(None);
                continue;
            }
            for &(a, b) in &facet.ranges {
                cut.values().append_slice(&values[a as usize * width..b as usize * width]);
            }
            cut.append(true);
            counts.push(Some(facet.kept as i64));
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
        for bad in ["5", "a-b", "900-100", "0:1-2", "x:1-2", "-1--2"] {
            assert!(MzRanges::parse(&[bad.to_string()]).is_err(), "{bad}");
        }
        assert!(MzRanges::parse(&["1-2".into(), "3-4".into()]).is_err());
        assert!(MzRanges::parse(&["2:1-2".into(), "2:3-4".into()]).is_err());
    }

    #[test]
    fn a_null_marker_follows_its_neighbours() {
        let mz = [Some(99.0), None, Some(100.5), None, None, Some(102.0), None];
        assert_eq!(keep_mask(&mz, 100.0, 101.0), [false, false, true, false, false, false, false]);
        assert_eq!(keep_mask(&mz, 100.0, 103.0), [false, false, true, true, true, true, true]);
    }

    #[test]
    fn delta_decoding_from_a_kept_point_is_exact() {
        let deltas = Float64Array::from(vec![0.1, 0.3, 0.7, 1.1]);
        let all = decode_values::<Float64Type>(&deltas, 100.0, true);
        // Points 2..5 start at the decoded point 2 and add deltas[2..4].
        let tail = Float64Array::from(vec![0.7, 1.1]);
        let again = decode_values::<Float64Type>(&tail, all[2].unwrap(), true);
        assert_eq!(again, all[2..].to_vec());
    }
}
